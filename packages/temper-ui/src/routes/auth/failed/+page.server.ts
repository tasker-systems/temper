/**
 * /auth/failed — where a sign-in that did not finish lands, with a way to start again.
 *
 * Outside the `(public)` group, which an install without a storefront redirects to /auth/login: a
 * failed sign-in must stop somewhere, not start another.
 */

import { safeReturnTo } from '$lib/server/return-to';
import { describeSignInFailure } from '$lib/sign-in-failure';
import type { PageServerLoad } from './$types';

export const load: PageServerLoad = async ({ locals, url }) => {
	const returnTo = safeReturnTo(url.searchParams.get('returnTo'), url.origin);
	return {
		...describeSignInFailure(url.searchParams.get('reason')),
		/** A sign-in in another tab may have finished: then there is nothing to start again. */
		signedIn: locals.user !== null,
		returnTo,
		signInHref: `/auth/login?returnTo=${encodeURIComponent(returnTo)}`,
	};
};
