/**
 * The account a page needs, or the one right answer when there is none.
 *
 * - No session: to `/auth/login`, and back here afterwards.
 * - A session that could not be confirmed (`locals.signInProblem`): an error page with a way to
 *   try again. Never a redirect to sign in: the provider would sign the person straight back in,
 *   and the page would fail the same way.
 */

import { error, redirect } from '@sveltejs/kit';

const SIGN_IN_UNCONFIRMED =
	'Temper could not load your account just now. You are still signed in. Try again in a moment.';

const SIGN_IN_REJECTED =
	'You signed in, but Temper did not accept the sign-in. Your account may be deactivated, or this site may be set up incorrectly. If trying again does not help, ask an administrator.';

type SignInProblem = NonNullable<App.Locals['signInProblem']>;

/** What the reader is told about a sign-in that could not be confirmed. */
export function signInProblemMessage(problem: SignInProblem): string {
	return problem === 'rejected' ? SIGN_IN_REJECTED : SIGN_IN_UNCONFIRMED;
}

type Account = {
	[K in 'user' | 'accessToken' | 'profile' | 'entitlements']: NonNullable<App.Locals[K]>;
};

export function requireAccount(locals: App.Locals, url: URL): Account {
	const { user, accessToken, profile, entitlements, signInProblem } = locals;
	if (signInProblem === 'rejected') {
		throw error(403, { message: signInProblemMessage(signInProblem), signIn: 'sign-in' });
	}
	if (signInProblem === 'unavailable') {
		// A person with a token still in hand would only be sent back here by `/auth/login`.
		throw error(503, {
			message: signInProblemMessage(signInProblem),
			signIn: user ? 'retry' : 'sign-in',
		});
	}
	if (!user || !accessToken || !profile || !entitlements) {
		const returnTo = encodeURIComponent(url.pathname + url.search);
		throw redirect(303, `/auth/login?returnTo=${returnTo}`);
	}
	return { user, accessToken, profile, entitlements };
}
