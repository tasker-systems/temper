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
 * Everything sign-out asks of the provider, discovery included, shares one budget,
 * `PROVIDER_BUDGET_MS`, so a provider that never answers cannot hold the response — and with it
 * the cookie deletion — past the platform's limit.
 *
 * The page continues by itself rather than this action answering with a redirect: the UI's
 * Content-Security-Policy restricts `form-action` to 'self', which browsers also apply to a
 * redirect that follows a form submission, and the provider is usually on another origin.
 */

import { APP_BASE_URL, endRefreshChain, logoutUrl } from '$lib/server/oidc';
import { clearSession, readSession } from '$lib/server/session';
import type { Actions, PageServerLoad } from './$types';

/** The longest sign-out waits on the provider, all of its calls together. */
const PROVIDER_BUDGET_MS = 5000;

/**
 * One deadline for everything sign-out asks of the provider: `race` settles with a step, or rejects
 * once `PROVIDER_BUDGET_MS` has passed since the budget was opened.
 */
function providerBudget() {
	let timer: ReturnType<typeof setTimeout> | undefined;
	const expired = new Promise<never>((_, reject) => {
		timer = setTimeout(
			() => reject(new Error(`the provider did not answer within ${PROVIDER_BUDGET_MS} ms`)),
			PROVIDER_BUDGET_MS,
		);
	});
	// Handled here so an expiry between steps is not an unhandled rejection; each race still sees it.
	expired.catch(() => {});
	return {
		race: <T>(step: Promise<T>): Promise<T> => Promise.race([step, expired]),
		close: () => clearTimeout(timer),
	};
}

export const load: PageServerLoad = async () => ({});

export const actions: Actions = {
	default: async ({ cookies }) => {
		const session = await readSession(cookies);
		clearSession(cookies);
		const budget = providerBudget();

		if (session?.refreshToken) {
			try {
				await budget.race(endRefreshChain(session.refreshToken));
			} catch (err) {
				console.error(
					'sign-out: the provider did not end the refresh chain; the local session is cleared',
					err instanceof Error ? err.message : String(err),
				);
			}
		}

		let continueTo = APP_BASE_URL;
		try {
			continueTo = await budget.race(logoutUrl(APP_BASE_URL));
		} catch (err) {
			console.error(
				'sign-out: the provider end-session address could not be resolved; returning home',
				err instanceof Error ? err.message : String(err),
			);
		}
		budget.close();
		return { continueTo };
	},
};
