/**
 * /auth/logout — sign-out.
 *
 * A GET shows a sign-out button and signs nobody out, so a cross-site link, image or prefetch
 * cannot end a session. The POST runs behind the UI's origin guard (`hooks.server.ts`, see
 * `$lib/server/csrf`). It signs the browser out whatever else happens (`signOut`), stops this
 * instance reusing a refresh of the session (`forgetRefreshes`), asks the provider to end the
 * session's refresh chain when the provider advertises that (`endRefreshChain`), and hands the page
 * the provider's RP-initiated logout address to continue to, which brings the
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
import { readSession, signOut } from '$lib/server/session';
import { forgetRefreshes } from '$lib/server/session-refresh';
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
	// A guard: every use goes through `race`, which already handles a rejection of `expired`.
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
		signOut(cookies, session);
		const refreshToken = session?.refreshToken ?? null;
		if (refreshToken) forgetRefreshes(refreshToken);
		const budget = providerBudget();
		try {
			return { continueTo: await askProvider(refreshToken, budget) };
		} finally {
			budget.close();
			// Again, for a refresh that began before the provider had ended the chain.
			if (refreshToken) forgetRefreshes(refreshToken);
		}
	},
};

/** Ends the refresh chain where the provider can, and resolves where the browser goes next. */
async function askProvider(
	refreshToken: string | null,
	budget: ReturnType<typeof providerBudget>,
): Promise<string> {
	if (refreshToken) {
		try {
			await budget.race(endRefreshChain(refreshToken));
		} catch (err) {
			console.error(
				'sign-out: the provider did not end the refresh chain; the local session is cleared',
				err instanceof Error ? err.message : String(err),
			);
		}
	}

	try {
		return await budget.race(logoutUrl(APP_BASE_URL));
	} catch (err) {
		console.error(
			'sign-out: the provider end-session address could not be resolved; returning home',
			err instanceof Error ? err.message : String(err),
		);
		return APP_BASE_URL;
	}
}
