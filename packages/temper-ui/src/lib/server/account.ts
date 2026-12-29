/**
 * The account a page needs, or the one right answer when there is none.
 *
 * - No session: to `/auth/login`, and back here afterwards.
 * - A session that could not be confirmed (`locals.signInProblem`): an error page with a way to
 *   try again. Never a redirect to sign in: the provider would sign the person straight back in,
 *   and the page would fail the same way.
 */

import { error, redirect } from '@sveltejs/kit';

const ACCOUNT_UNREAD =
	'Temper could not load your account just now. You are still signed in. Try again in a moment, and ask an administrator if it keeps happening.';

const SIGN_IN_UNRENEWED = 'Temper could not renew your sign-in just now. Try again in a moment.';

const SIGN_IN_REJECTED =
	'You signed in, but Temper did not accept the sign-in. Your account may be deactivated, or this site may be set up incorrectly. If trying again does not help, ask an administrator.';

interface Problem {
	status: 403 | 503;
	message: string;
}

/** What the reader is told about a sign-in that could not be confirmed, or `null` when it was. */
export function signInProblem(locals: App.Locals): Problem | null {
	if (!locals.signInProblem) return null;
	if (locals.signInProblem === 'rejected') return { status: 403, message: SIGN_IN_REJECTED };
	return { status: 503, message: locals.user ? ACCOUNT_UNREAD : SIGN_IN_UNRENEWED };
}

type Account = {
	[K in 'user' | 'accessToken' | 'profile' | 'entitlements']: NonNullable<App.Locals[K]>;
};

/** The one right answer to a request without the account it needs. */
function noAccount(locals: App.Locals, url: URL): never {
	const problem = signInProblem(locals);
	if (problem) {
		// A person with a token still in hand would only be sent back here by `/auth/login`.
		const signIn = locals.user ? 'retry' : 'sign-in';
		throw error(problem.status, { message: problem.message, signIn });
	}
	const returnTo = encodeURIComponent(url.pathname + url.search);
	throw redirect(303, `/auth/login?returnTo=${returnTo}`);
}

export function requireAccount(locals: App.Locals, url: URL): Account {
	const { user, accessToken, profile, entitlements } = locals;
	if (!user || !accessToken || !profile || !entitlements) return noAccount(locals, url);
	return { user, accessToken, profile, entitlements };
}

/**
 * The access token a page reads and writes with. Every page load under `(app)` asks for it here:
 * moving between pages does not run the layout's load again, so the layout's own gate is not enough.
 */
export function requireToken(locals: App.Locals, url: URL): string {
	return locals.accessToken ?? noAccount(locals, url);
}
