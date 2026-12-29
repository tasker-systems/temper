/**
 * Encrypted session cookie management.
 *
 * Sessions are stored as a JWE (JSON Web Encryption) cookie using
 * `dir`/`A256GCM`. The symmetric key is derived from `SESSION_SECRET` via
 * SHA-256, so the secret must be at least 32 random bytes' worth of entropy
 * (typically a 64-character hex string or a 44-character base64 string).
 *
 * The session payload holds the access_token, refresh_token (if granted),
 * id_token claims, and the expiry. We do NOT store the temper Profile in the
 * cookie — it's fetched fresh on every request via `hooks.server.ts` to keep
 * entitlements current. The cookie's job is just to remember "who is this
 * person" between requests.
 *
 * Responses can reach the browser in any order, so no response but a sign-out deletes the session
 * cookie: the deletion could land after a newer cookie and take that one with it. Instead a
 * response that ends a session, a sign-out included, names, in a cookie of its own, exactly what
 * ended (`endSession`, `signOut`), and a session so named is not used again. A newer session is
 * never the one named. (A renewed cookie can still land after the person signed out AND signed in
 * again. It replaces the new session, and because it is one signed out of, the person has to sign
 * in once more.)
 */

import { createHash } from 'node:crypto';
import type { Cookies } from '@sveltejs/kit';
import { CompactEncrypt, compactDecrypt } from 'jose';
import { SESSION_SECRET } from '$env/static/private';
import type { OidcIdTokenClaims } from './oidc';

const COOKIE_NAME = 'temper_session';
/** Names the session last signed out of, whichever refresh of it a late response may bring back. */
const SIGNED_OUT_COOKIE_NAME = 'temper_signed_out';
/** Names the one set of tokens last refused, and by whom: `<SessionEnd>.<fingerprint>`. */
const ENDED_COOKIE_NAME = 'temper_session_ended';
/** One cookie per sign-in in progress, so sign-ins in several tabs do not overwrite each other. */
const PKCE_COOKIE_PREFIX = 'temper_pkce_';
/** Sign-ins one browser may have in progress; starting another drops the oldest. */
const MAX_PENDING_SIGN_INS = 5;
/**
 * Session-cookie ceiling: 30 days. A choice, and the follower rather than the leader.
 *
 * The authority over how long a session can live is the AS's refresh-chain bound
 * (`AS_REFRESH_CHAIN_MAX_SECONDS`, default 90 days, temper-cloud's oauth endpoints):
 * a cookie — stolen or otherwise — cannot outlive the refresh chain it rides, and an
 * operator tightens session lifetime by tightening THAT, not this. Thirty days equals
 * the default per-token refresh TTL (`AS_REFRESH_TTL_SECONDS`): the cookie only has to
 * outlive one refresh cycle, because hooks.server.ts re-writes it on every refresh —
 * the ceiling slides forward with activity, while inactivity still dies with the chain.
 *
 * Deliberately NOT separately configurable: a second knob for the same ceiling would be
 * one security-relevant fact stated in two places, and the two would drift.
 *
 * What bounds the blast radius of these 30 days: the payload is JWE-sealed (header
 * above), the cookie is httpOnly/secure/sameSite=lax, and entitlements are never read
 * from it — the profile is re-fetched on every request, so authorization is always
 * current even mid-cookie.
 */
const COOKIE_MAX_AGE_SECONDS = 60 * 60 * 24 * 30; // 30 days
/**
 * Longer than the session cookie's, so that no session a late response brings back outlives the
 * record that it ended.
 */
const ENDED_COOKIE_MAX_AGE_SECONDS = COOKIE_MAX_AGE_SECONDS + 60 * 60 * 24;
const PKCE_COOKIE_MAX_AGE_SECONDS = 60 * 10; // 10 minutes — login flow window

/**
 * Persistent session payload — survives across requests.
 */
export interface SessionData {
	accessToken: string;
	refreshToken: string | null;
	/** The claims of the sign-in itself. A refresh carries them over unchanged. */
	idTokenClaims: OidcIdTokenClaims;
	/** Unix seconds when the access_token expires. */
	expiresAt: number;
	/** Unix seconds when the person signed in. Absent from a cookie an older build wrote. */
	signedInAt?: number;
}

/**
 * Who refused a session's tokens: `refresh`, the provider refused to renew them (the access token
 * stays good until it expires); `access`, the API refused the access token itself.
 */
export type SessionEnd = 'refresh' | 'access';

/**
 * Short-lived state held during the redirect dance between /auth/login and
 * /auth/callback. Contains the CSRF state, PKCE verifier, and where to send
 * the user after a successful login.
 */
export interface PkceData {
	state: string;
	verifier: string;
	returnTo: string;
}

const sessionKey = createHash('sha256').update(SESSION_SECRET).digest();

async function encrypt(payload: object): Promise<string> {
	const json = new TextEncoder().encode(JSON.stringify(payload));
	return new CompactEncrypt(json)
		.setProtectedHeader({ alg: 'dir', enc: 'A256GCM' })
		.encrypt(sessionKey);
}

async function decrypt<T>(token: string): Promise<T> {
	const { plaintext } = await compactDecrypt(token, sessionKey);
	return JSON.parse(new TextDecoder().decode(plaintext)) as T;
}

// ---------------------------------------------------------------------------
// Main session cookie
// ---------------------------------------------------------------------------

export async function readSession(cookies: Cookies): Promise<SessionData | null> {
	const raw = cookies.get(COOKIE_NAME);
	if (!raw) return null;
	try {
		return await decrypt<SessionData>(raw);
	} catch {
		// Tampered with, or sealed with a key since rotated: nobody is signed in by it. It stays until
		// the next sign-in replaces it, for the reason in the header.
		return null;
	}
}

export async function writeSession(cookies: Cookies, data: SessionData): Promise<void> {
	const encrypted = await encrypt(data);
	cookies.set(COOKIE_NAME, encrypted, {
		path: '/',
		httpOnly: true,
		secure: true,
		sameSite: 'lax',
		maxAge: COOKIE_MAX_AGE_SECONDS,
	});
}

/** The sign-in a session came from: the same for every refresh of it, and for no other sign-in. */
function signInId(session: SessionData): string {
	return fingerprint(JSON.stringify([session.idTokenClaims, session.signedInAt ?? null]));
}

function fingerprint(value: string): string {
	return createHash('sha256').update(value).digest('base64url');
}

function setEndedCookie(cookies: Cookies, name: string, value: string): void {
	cookies.set(name, value, {
		path: '/',
		httpOnly: true,
		secure: true,
		sameSite: 'lax',
		maxAge: ENDED_COOKIE_MAX_AGE_SECONDS,
	});
}

/** Whether the browser signed out of this session, or of an earlier or later refresh of it. */
export function isSignedOut(cookies: Cookies, session: SessionData): boolean {
	return cookies.get(SIGNED_OUT_COOKIE_NAME) === signInId(session);
}

/** Who has already refused the tokens this session holds, or `null` when nobody has. */
export function sessionEnd(cookies: Cookies, session: SessionData): SessionEnd | null {
	const [by, named] = cookies.get(ENDED_COOKIE_NAME)?.split('.') ?? [];
	if (named !== fingerprint(session.accessToken)) return null;
	return by === 'refresh' || by === 'access' ? by : null;
}

/**
 * Record that the tokens this session holds were refused. The session cookie stays where it is: a
 * concurrent request may have renewed the session, and its cookie holds other tokens.
 */
export function endSession(cookies: Cookies, session: SessionData, by: SessionEnd): void {
	setEndedCookie(cookies, ENDED_COOKIE_NAME, `${by}.${fingerprint(session.accessToken)}`);
}

/**
 * Sign the browser out: the cookie goes, and the session is recorded as signed out so that a
 * refresh still in flight cannot bring it back.
 */
export function signOut(cookies: Cookies, session: SessionData | null): void {
	cookies.delete(COOKIE_NAME, { path: '/' });
	if (session) setEndedCookie(cookies, SIGNED_OUT_COOKIE_NAME, signInId(session));
}

// ---------------------------------------------------------------------------
// PKCE / state cookies (set in /auth/login, consumed in /auth/callback)
// ---------------------------------------------------------------------------

function pkceCookieName(state: string): string {
	return `${PKCE_COOKIE_PREFIX}${fingerprint(state).slice(0, 22)}`;
}

/** What `/auth/login` stashed for the sign-in `state` names, or `null` when this browser has none. */
export async function readPkce(cookies: Cookies, state: string): Promise<PkceData | null> {
	const raw = cookies.get(pkceCookieName(state));
	if (!raw) return null;
	try {
		const pkce = await decrypt<PkceData>(raw);
		return pkce.state === state ? pkce : null;
	} catch {
		clearPkce(cookies, state);
		return null;
	}
}

export async function writePkce(cookies: Cookies, data: PkceData): Promise<void> {
	// A browser sends its cookies oldest first, so the ones dropped are the oldest sign-ins.
	const pending = cookies.getAll().filter(({ name }) => name.startsWith(PKCE_COOKIE_PREFIX));
	for (const { name } of pending.slice(0, Math.max(0, pending.length + 1 - MAX_PENDING_SIGN_INS))) {
		cookies.delete(name, { path: '/' });
	}
	cookies.set(pkceCookieName(data.state), await encrypt(data), {
		path: '/',
		httpOnly: true,
		secure: true,
		sameSite: 'lax',
		maxAge: PKCE_COOKIE_MAX_AGE_SECONDS,
	});
}

export function clearPkce(cookies: Cookies, state: string): void {
	cookies.delete(pkceCookieName(state), { path: '/' });
}
