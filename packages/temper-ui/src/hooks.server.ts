/**
 * Request middleware for every SvelteKit request.
 *
 * Before anything else, browser-facing API/MCP/OAuth/discovery paths are
 * reverse-proxied to the operator-configurable upstream (see `proxy.ts`) — this
 * replaces the old hardcoded `vercel.json` rewrites so self-hosted installs can
 * point those paths at their own API host purely through env. All other requests
 * fall through to session hydration below.
 *
 * Session hydration pipeline:
 *   1. Read the encrypted session cookie. No cookie, or one the browser has signed
 *      out of → unauthenticated locals and return.
 *   2. If the access_token is within REFRESH_THRESHOLD_SECONDS of expiring, refresh
 *      it (`$lib/server/session-refresh`) and persist the renewed tokens. A provider
 *      that does not answer leaves the session as it is. A provider that refuses
 *      leaves the access_token in use until it expires, and then the session is over.
 *   3. Populate `locals.user` from the cached id_token claims and
 *      `locals.accessToken` from the (possibly refreshed) access_token.
 *   4. Fetch the temper profile via `/api/profile`. This is the source of
 *      truth for `entitlements` (system_access, is_admin) and is intentionally
 *      called on every request so admin/system_access changes propagate
 *      without requiring re-login. The call is cheap and the profile is
 *      hot in pgbouncer.
 *
 * No step deletes the session cookie: a session that is over is recorded as such
 * (`endSession`), because a deletion could land after a concurrent request's renewed cookie.
 *
 * A request whose sign-in could not be confirmed carries `locals.signInProblem`, which the
 * loads that need an account turn into a page with a way to try again (`$lib/server/account`).
 */

// Register OTLP span export before anything else runs. Side-effecting by design;
// a no-op when no OTLP endpoint is configured (local dev, endpoint-less installs).
import '$lib/server/telemetry/register';

import { type Cookies, type Handle, type HandleServerError, text } from '@sveltejs/kit';
import { ApiError, apiGet } from '$lib/server/api';
import { describeFailure } from '$lib/server/bounded';
import { CSRF_FORBIDDEN_MESSAGE, isForbiddenCrossOriginFormPost } from '$lib/server/csrf';
import { REFRESH_THRESHOLD_SECONDS } from '$lib/server/oidc';
import { isProxiedPath, proxyRequest } from '$lib/server/proxy';
import { applySecurityHeaders } from '$lib/server/security-headers';
import {
	endSession,
	isSignedOut,
	readSession,
	type SessionData,
	sessionEnd,
	writeSession,
} from '$lib/server/session';
import { refreshOnce } from '$lib/server/session-refresh';
import { traceRequest } from '$lib/server/telemetry/request-span';
import {
	decodePreference,
	isMarketingRoute,
	pageTheme,
	THEME_COOKIE,
	withPageTheme,
} from '$lib/theme';
import type { ProfileWithEntitlements } from '$lib/types';

/**
 * What a failed read is allowed to say once it has left the server.
 *
 * SvelteKit's default sanitises every rejection to `{ message: 'Internal Error' }` — including a
 * **streamed** one, which takes the same path (`handle_error_and_jsonify`, then devalue) on its way
 * into the chunk a `{:catch}` is resolved from. `[found — 2026-08-21]` That is why the give-up in
 * `$lib/server/bounded` had a `label` nothing read: a class cannot survive serialisation, so no
 * amount of care in the template could have recovered it. A hook is the only place the app gets to
 * put something on the far side.
 *
 * It adds **one** field and changes nothing else: every other error keeps SvelteKit's own sanitised
 * message, so this is not a route for internals to escape. See `App.Error` in `src/app.d.ts`.
 *
 * The `console.error` replaces the default's own logging, which stops the moment a hook is exported.
 * It keeps that default's shape — status, method, path, and the error itself for everything except a
 * 404, where SvelteKit logged the line alone because a missing route is routing, not a fault.
 */
export const handleError: HandleServerError = ({ error, message, status, event }) => {
	// A rejection a branch raises ON PURPOSE is not a fault and is not logged. Every rejected
	// streamed promise arrives here, including ones that mean "no read ran" rather than "a read
	// failed" — and logging those buries the real entries under traffic-proportional noise. The
	// flag is duck-typed rather than an imported class so a load can mark its own expected
	// rejections without this file learning about every one of them.
	const expected = (error as { expected?: boolean } | null)?.expected === true;
	// The pathname and the error's own fields are caller-influenced and bounded; the
	// error OBJECT is not logged — an `ApiError` carries the upstream response body
	// as `body`, and Node's inspect of it would dump that into the log stream.
	const where = `[${status}] ${event.request.method} ${event.url.pathname.slice(0, 512)}`;
	const err = error as { name?: string; message?: string } | null;
	const summary = `${err?.name ?? 'Error'}: ${String(err?.message ?? message).slice(0, 512)}`;
	if (status === 404 || expected) console.error(where);
	else console.error(where, summary, error instanceof Error ? error.stack : undefined);

	return describeFailure(error, message);
};

// The exported hook wraps the whole request in a server span (parented on the inbound
// `traceparent`) and runs the body inside its active context, so every outbound fetch —
// the reverse proxy AND the SSR data loaders — propagates the span. The span is opened
// around `handleRequest` in its entirety, before the proxy short-circuit, because the
// browser→ui→api acceptance hop returns early from the proxy and never reaches `resolve`.
export const handle: Handle = (input) => traceRequest(input.event, () => handleRequest(input));

const handleRequest = async (input: Parameters<Handle>[0]): Promise<Response> => {
	// A path that opens with `//` is refused before anything routes it. SvelteKit 2 derives an
	// enhanced form's action from the page's own path, so on a route that matched `//host/…` the
	// action would be protocol-relative and the form's navigation would leave for `host`
	// (GHSA-pfhg-q3qv-9q6r, fixed only in kit 3). No route here matches such a path today — there is
	// no catch-all — so this makes that safety structural rather than incidental. No proxied root
	// opens with `//` either, which is why it can stand ahead of the proxy short-circuit.
	if (input.event.url.pathname.startsWith('//')) {
		const refused = new Response('Not Found', { status: 404 });
		applySecurityHeaders(refused.headers);
		return refused;
	}

	// Reverse-proxy the API/MCP/OAuth/discovery surface to the upstream host
	// before any SvelteKit handling. These paths are not UI routes. This
	// includes the SAML ACS (`/oauth/saml/acs`), which by design takes a
	// cross-origin form POST from the IdP — authenticated by the SAML layer,
	// not by origin — so it must forward upstream before the CSRF guard below.
	if (isProxiedPath(input.event.url.pathname)) {
		return proxyRequest(input.event);
	}

	// Everything below is a response this app renders, so this app sets its baseline headers on it.
	// A proxied response is not one of them: it carries the upstream's own, which the upstream sets
	// for itself. One owner per response.
	//
	// Every page it renders is served in the reader's theme ($lib/theme), whichever of
	// `renderRequest`'s exits resolves it — so the theme is bound to `resolve` here, once, rather
	// than at each exit.
	const response = await renderRequest({ ...input, resolve: themedResolve(input.resolve) });
	applySecurityHeaders(response.headers);
	return response;
};

type Resolve = Parameters<Handle>[0]['resolve'];

/** `resolve`, with `app.html`'s root attribute rewritten to the theme this page is served in. */
const themedResolve =
	(resolve: Resolve): Resolve =>
	(e, opts) => {
		const served = pageTheme(
			decodePreference(e.cookies.get(THEME_COOKIE)),
			isMarketingRoute(e.route.id),
		);
		return resolve(e, {
			...opts,
			transformPageChunk: async (chunk) => {
				const html = opts?.transformPageChunk ? await opts.transformPageChunk(chunk) : chunk.html;
				return html === undefined ? undefined : withPageTheme(html, served);
			},
		});
	};

/** An access token with less than this left may expire before the API reads it. */
const EXPIRY_MARGIN_SECONDS = 5;

/**
 * How long after a sign-in the API refusing its token is not answered with another sign-in. The
 * provider would sign the person straight back in, and the API would refuse that token too.
 */
const FRESH_SIGN_IN_SECONDS = 5 * 60;

/**
 * What `/api/profile` answers, with status 401, when it could not do its part of the check. The
 * words are the API's own: `UNAVAILABLE_MESSAGE` in `temper-services`' `error`, and the email
 * lookup's in its `auth::email`.
 */
const API_CHECK_FAILED = new Set<unknown>([
	'Unauthorized: Authentication service unavailable',
	'Unauthorized: Token missing email claim and userinfo lookup failed',
]);

const nowSeconds = () => Math.floor(Date.now() / 1000);

/** Whether the API refused this access token itself, rather than failing to check it. */
function isTokenRefused(err: unknown): boolean {
	if (!(err instanceof ApiError) || err.status !== 401) return false;
	const body = err.body as { error?: { message?: unknown } } | null | undefined;
	return !API_CHECK_FAILED.has(body?.error?.message);
}

/**
 * The session to serve this request with, refreshed when it is due: `null` when it is over, and
 * `'unavailable'` when its access token has expired and the provider could not be asked for another.
 */
async function currentSession(
	cookies: Cookies,
	session: SessionData,
): Promise<SessionData | 'unavailable' | null> {
	const remaining = session.expiresAt - nowSeconds();
	const usable = remaining > EXPIRY_MARGIN_SECONDS;
	const end = sessionEnd(cookies, session);
	if (end === 'access') return null;
	if (remaining >= REFRESH_THRESHOLD_SECONDS) return session;
	if (end === 'refresh' || !session.refreshToken) return usable ? session : null;

	const refresh = await refreshOnce(session.refreshToken);
	if (refresh.kind === 'refreshed') {
		const renewed: SessionData = {
			...session,
			accessToken: refresh.tokens.access_token,
			refreshToken: refresh.tokens.refresh_token ?? session.refreshToken,
			expiresAt: refresh.expiresAt,
		};
		await writeSession(cookies, renewed);
		return renewed;
	}
	if (refresh.kind === 'refused') {
		endSession(cookies, session, 'refresh');
		return usable ? session : null;
	}
	return usable ? session : 'unavailable';
}

const renderRequest = async ({ event, resolve }: Parameters<Handle>[0]): Promise<Response> => {
	// SvelteKit's built-in `checkOrigin` is disabled (svelte.config.js) so the
	// proxied ACS POST above isn't blocked pre-hook. Re-apply the equivalent
	// origin guard here, scoped to the UI's own routes.
	if (isForbiddenCrossOriginFormPost(event.request, event.url.origin)) {
		return text(CSRF_FORBIDDEN_MESSAGE, { status: 403 });
	}

	event.locals.user = null;
	event.locals.accessToken = null;
	event.locals.profile = null;
	event.locals.entitlements = null;
	event.locals.signInProblem = null;

	// Signing out reads the session cookie itself, and needs no renewed one.
	if (event.route.id === '/auth/logout') {
		return resolve(event);
	}

	const stored = await readSession(event.cookies);
	if (!stored || isSignedOut(event.cookies, stored)) {
		return resolve(event);
	}
	const session = await currentSession(event.cookies, stored);
	if (session === 'unavailable') {
		event.locals.signInProblem = 'unavailable';
		return resolve(event);
	}
	if (!session) {
		return resolve(event);
	}

	try {
		const profileResponse = await apiGet<ProfileWithEntitlements>(
			'/api/profile',
			session.accessToken,
		);
		const { entitlements, ...profile } = profileResponse;
		event.locals.profile = profile;
		event.locals.entitlements = entitlements;
	} catch (err) {
		if (isTokenRefused(err)) {
			if (nowSeconds() - (session.signedInAt ?? 0) < FRESH_SIGN_IN_SECONDS) {
				// Said, not retried: see FRESH_SIGN_IN_SECONDS. The session stays, so that it can be
				// signed out of.
				event.locals.signInProblem = 'rejected';
			} else {
				endSession(event.cookies, session, 'access');
			}
			return resolve(event);
		}
		console.error('Failed to fetch /api/profile in hooks.server.ts', err);
		event.locals.signInProblem = 'unavailable';
	}

	const { idTokenClaims } = session;
	event.locals.accessToken = session.accessToken;
	event.locals.user = {
		sub: idTokenClaims.sub,
		email: idTokenClaims.email ?? null,
		name: idTokenClaims.name ?? null,
		picture: idTokenClaims.picture ?? null,
	};

	return resolve(event);
};
