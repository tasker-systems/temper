/**
 * GET /auth/callback — the OIDC provider redirects here after the user
 * completes login.
 *
 * Finds the sign-in the CSRF `state` parameter names among the ones this browser
 * started (each has its own PKCE cookie, so several tabs can sign in at once),
 * exchanges the authorization code for tokens, and writes an encrypted session
 * cookie before redirecting to the user's original destination (or the first
 * view, `ARRIVAL`).
 *
 * On any error (unknown state, expired code, provider down) the user lands on
 * /auth/failed, which says what happened in our own words and offers the sign-in
 * again.
 */

import { redirect } from '@sveltejs/kit';
import { exchangeCode, identityClaimsFromTokens, isGrantRefused } from '$lib/server/oidc';
import { safeReturnTo } from '$lib/server/return-to';
import { clearPkce, readPkce, writeSession } from '$lib/server/session';
import { type SignInFailure, signInFailedPath } from '$lib/sign-in-failure';
import type { RequestHandler } from './$types';

/** The OAuth errors that say the provider failed, rather than turned the person away. */
const PROVIDER_FAILURES = new Set(['temporarily_unavailable', 'server_error']);

function failureOf(error: string): SignInFailure {
	if (PROVIDER_FAILURES.has(error)) return 'unavailable';
	return error === 'access_denied' ? 'refused' : 'failed';
}

export const GET: RequestHandler = async ({ url, cookies }) => {
	const code = url.searchParams.get('code');
	const state = url.searchParams.get('state');
	const error = url.searchParams.get('error');

	const pkce = state ? await readPkce(cookies, state) : null;
	// Checked again here rather than trusted from the cookie: a cookie written by an older build
	// may carry a value that was never checked.
	const returnTo = pkce ? safeReturnTo(pkce.returnTo, url.origin) : undefined;
	const fail = (reason: SignInFailure): never => {
		if (pkce) clearPkce(cookies, pkce.state);
		throw redirect(303, signInFailedPath(reason, returnTo));
	};

	if (error) {
		// All three values ride the request URL — caller-chosen content at
		// caller-chosen length. Bounded before they reach the log stream.
		console.warn('OIDC callback returned error', {
			error: error.slice(0, 128),
			description: url.searchParams.get('error_description')?.slice(0, 512),
		});
		return fail(failureOf(error));
	}

	if (!code || !state) {
		return fail('failed');
	}

	if (!pkce) {
		// The state is nonce material: identified by shape rather than logged whole.
		console.warn('OIDC callback names no sign-in this browser started', {
			receivedLen: state.length,
		});
		return fail('lost');
	}

	let tokens: Awaited<ReturnType<typeof exchangeCode>>;
	try {
		tokens = await exchangeCode(code, pkce.verifier);
	} catch (err) {
		console.error('OIDC token exchange failed', err);
		return fail(isGrantRefused(err) ? 'lost' : 'unavailable');
	}

	let idTokenClaims: ReturnType<typeof identityClaimsFromTokens>;
	try {
		idTokenClaims = identityClaimsFromTokens(tokens);
	} catch (err) {
		console.error('OIDC identity decode failed', err);
		return fail('failed');
	}

	const now = Math.floor(Date.now() / 1000);
	await writeSession(cookies, {
		accessToken: tokens.access_token,
		refreshToken: tokens.refresh_token ?? null,
		idTokenClaims,
		expiresAt: now + tokens.expires_in,
		signedInAt: now,
	});

	clearPkce(cookies, pkce.state);

	throw redirect(303, returnTo ?? safeReturnTo(null, url.origin));
};
