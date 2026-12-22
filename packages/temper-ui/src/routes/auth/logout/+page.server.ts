/**
 * /auth/logout — sign-out.
 *
 * A GET shows a sign-out button and signs nobody out, so a cross-site link, image or prefetch
 * cannot end a session. The POST runs behind the UI's origin guard (`hooks.server.ts`, see
 * `$lib/server/csrf`). It clears the session cookie whatever else happens, asks the provider to
 * end the session's refresh chain when the provider advertises that (`endRefreshChain`), and
 * hands the page the provider's RP-initiated logout address to continue to, which brings the
 * browser back to APP_URL — that address must be registered with the provider as a post-logout
 * redirect (`AS_POST_LOGOUT_REDIRECTS` on temper's own authorization server, Allowed Logout URLs
 * on Auth0).
 *
 * Each call to the provider is held to `PROVIDER_STEP_DEADLINE_MS`, so a provider that never
 * answers cannot hold the response — and with it the cookie deletion — past the platform's limit.
 *
 * The page continues by itself rather than this action answering with a redirect: the UI's
 * Content-Security-Policy restricts `form-action` to 'self', which browsers also apply to a
 * redirect that follows a form submission, and the provider is usually on another origin.
 */

import { APP_BASE_URL, endRefreshChain, logoutUrl } from '$lib/server/oidc';
import { clearSession, readSession } from '$lib/server/session';
import type { Actions, PageServerLoad } from './$types';

/** The longest sign-out waits on any one call to the provider, discovery included. */
const PROVIDER_STEP_DEADLINE_MS = 5000;

/** Settles with `step`, or rejects once `PROVIDER_STEP_DEADLINE_MS` has passed. */
function withinDeadline<T>(step: Promise<T>, what: string): Promise<T> {
	let timer: ReturnType<typeof setTimeout> | undefined;
	const deadline = new Promise<never>((_, reject) => {
		timer = setTimeout(
			() => reject(new Error(`${what} did not answer within ${PROVIDER_STEP_DEADLINE_MS} ms`)),
			PROVIDER_STEP_DEADLINE_MS,
		);
	});
	return Promise.race([step, deadline]).finally(() => clearTimeout(timer));
}

export const load: PageServerLoad = async () => ({});

export const actions: Actions = {
	default: async ({ cookies }) => {
		const session = await readSession(cookies);
		clearSession(cookies);

		if (session?.refreshToken) {
			try {
				await withinDeadline(endRefreshChain(session.refreshToken), 'the end-session request');
			} catch (err) {
				console.error(
					'sign-out: the provider did not end the refresh chain; the local session is cleared',
					err instanceof Error ? err.message : String(err),
				);
			}
		}

		let continueTo = APP_BASE_URL;
		try {
			continueTo = await withinDeadline(logoutUrl(APP_BASE_URL), 'provider discovery');
		} catch (err) {
			console.error(
				'sign-out: the provider end-session address could not be resolved; returning home',
				err instanceof Error ? err.message : String(err),
			);
		}
		return { continueTo };
	},
};
