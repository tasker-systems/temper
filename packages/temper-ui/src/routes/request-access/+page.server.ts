/**
 * /request-access — landing page for users who are authenticated but do not
 * yet have system access.
 *
 * This route deliberately lives OUTSIDE the (app) layout group because the
 * (app) gate redirects unapproved users HERE. Putting it inside (app) would
 * cause an infinite redirect loop.
 *
 * The load function requires an account (`requireAccount`) but does NOT
 * require system_access. If the user already has system access (e.g. they
 * navigate here directly after approval), bounce them to the first view.
 *
 * Form actions:
 *   - default `submit` → POST /api/access/requests
 *   - `withdraw`       → DELETE /api/access/requests/me
 */

import { fail, redirect } from '@sveltejs/kit';
import { ARRIVAL } from '$lib/first-view';
import { requireAccount, signInProblemMessage } from '$lib/server/account';
import { ApiError, apiDelete, apiGet, apiPost } from '$lib/server/api';
import type { JoinRequest, PublicSystemSettings } from '$lib/types';
import type { Actions, PageServerLoad } from './$types';

export const load: PageServerLoad = async ({ locals, url }) => {
	const { user, accessToken, profile, entitlements } = requireAccount(locals, url);

	if (entitlements.system_access) {
		throw redirect(303, ARRIVAL);
	}

	const [ownRequest, settings] = await Promise.all([
		// "No request on file" is a `null` the wire itself carries on a 200; a failed read must
		// never arrive wearing that null. The settings endpoint declares 200 and 401 and no
		// other answer, so any failure of either read is a failure of the load.
		apiGet<JoinRequest | null>('/api/access/requests/me', accessToken),
		apiGet<PublicSystemSettings>('/api/access/settings', accessToken),
	]);

	return {
		user,
		profile,
		ownRequest,
		settings,
	};
};

export const actions: Actions = {
	submit: async ({ request, locals }) => {
		const form = await request.formData();
		const message = (form.get('message') ?? '').toString().trim();

		if (!locals.accessToken) {
			if (locals.signInProblem) {
				return fail(503, { error: signInProblemMessage(locals.signInProblem), message });
			}
			throw redirect(303, '/auth/login?returnTo=/request-access');
		}

		const acceptedTerms = form.get('accepted_terms') === 'on';
		const termsVersion = (form.get('terms_version') ?? '').toString();

		if (!acceptedTerms) {
			return fail(400, { error: 'You must accept the terms to request access.', message });
		}

		try {
			await apiPost<JoinRequest>('/api/access/requests', locals.accessToken, {
				message: message || null,
				source: 'web',
				accepted_terms_version: termsVersion || null,
			});
		} catch (err) {
			if (err instanceof ApiError) {
				return fail(err.status, {
					error: err.message,
					message,
				});
			}
			throw err;
		}

		// Successful submit — fall through to a redirect so the load runs
		// fresh and the page renders the "pending" state.
		throw redirect(303, '/request-access');
	},

	withdraw: async ({ locals }) => {
		if (!locals.accessToken) {
			if (locals.signInProblem) {
				return fail(503, { error: signInProblemMessage(locals.signInProblem) });
			}
			throw redirect(303, '/auth/login?returnTo=/request-access');
		}

		try {
			await apiDelete('/api/access/requests/me', locals.accessToken);
		} catch (err) {
			if (err instanceof ApiError) {
				return fail(err.status, { error: err.message });
			}
			throw err;
		}

		throw redirect(303, '/request-access');
	},
};
