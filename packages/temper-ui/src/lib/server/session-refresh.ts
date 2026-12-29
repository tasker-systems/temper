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
 *
 * Ten seconds, the length of the default window in which temper's authorization server takes a
 * spent token for a client's retry (`AS_REFRESH_REPLAY_GRACE_SECONDS`). A token that comes back
 * later than that is for the provider to judge, not for this instance to answer.
 */
export const REUSE_MS = 10_000;

interface Refresh {
	outcome: Promise<RefreshOutcome>;
	/** The key of the refresh token the answer brought, once it has arrived with one. */
	renewedKey?: string;
	/** When the answer stops being reused, in Unix milliseconds. Never, while it is awaited. */
	reuseUntil: number;
}

/**
 * Keyed by the hash of the whole refresh token. A refresh token belongs to one session, so only
 * requests that already hold that session's cookie can reach its entry.
 */
const refreshes = new Map<string, Refresh>();

function keyOf(refreshToken: string): string {
	return createHash('sha256').update(refreshToken).digest('base64url');
}

export function refreshOnce(refreshToken: string): Promise<RefreshOutcome> {
	// Swept here rather than by a timer: a suspended instance runs its timers late.
	for (const [key, { reuseUntil }] of refreshes) {
		if (reuseUntil <= Date.now()) refreshes.delete(key);
	}

	const key = keyOf(refreshToken);
	const known = refreshes.get(key);
	if (known) return known.outcome;

	const refresh: Refresh = {
		reuseUntil: Number.POSITIVE_INFINITY,
		outcome: attempt(refreshToken).then((outcome) => {
			// An unavailable provider is asked again by the next request.
			refresh.reuseUntil = outcome.kind === 'unavailable' ? 0 : Date.now() + REUSE_MS;
			if (outcome.kind === 'refreshed' && outcome.tokens.refresh_token) {
				refresh.renewedKey = keyOf(outcome.tokens.refresh_token);
			}
			return outcome;
		}),
	};
	refreshes.set(key, refresh);
	return refresh.outcome;
}

/**
 * Stop reusing every answer this instance can link to this refresh token through its renewals, one
 * still awaited included. For sign-out: a later request that still carries the session's cookie is then answered
 * by the provider. Requests already waiting still get their answer.
 */
export function forgetRefreshes(refreshToken: string): void {
	const line = new Set([keyOf(refreshToken)]);
	let known: number;
	do {
		known = line.size;
		for (const [key, { renewedKey }] of refreshes) {
			if (renewedKey && (line.has(key) || line.has(renewedKey))) line.add(key).add(renewedKey);
		}
	} while (line.size > known);
	for (const key of line) refreshes.delete(key);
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
