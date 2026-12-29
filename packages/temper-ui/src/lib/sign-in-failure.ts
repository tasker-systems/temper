/**
 * Why a sign-in did not finish, as `/auth/failed` is told it and says it.
 *
 * Only these words reach the page. The provider's own error text rides the URL it returns the
 * browser on, where anyone can write it, so it goes to the log and never to the reader.
 */

const FAILURES = {
	refused: {
		title: 'Sign-in was cancelled or refused',
		detail: 'The sign-in service did not sign you in. You can try again, or use another account.',
	},
	unavailable: {
		title: 'Sign-in is not available right now',
		detail:
			'The sign-in service did not answer. Nothing is wrong with your account. Try again in a moment.',
	},
	lost: {
		title: 'This sign-in can no longer be finished',
		detail:
			'It took too long, was already used, or was started in another browser. Start again here.',
	},
	failed: {
		title: 'Sign-in did not finish',
		detail: 'Something went wrong while signing you in. Please try again.',
	},
} as const;

export type SignInFailure = keyof typeof FAILURES;

/** What to say for `reason`. Anything that is not one of ours reads as `failed`. */
export function describeSignInFailure(reason: string | null): { title: string; detail: string } {
	return reason !== null && Object.hasOwn(FAILURES, reason)
		? FAILURES[reason as SignInFailure]
		: FAILURES.failed;
}

/** The page that says it, holding on to where the reader was headed. */
export function signInFailedPath(reason: SignInFailure, returnTo?: string): string {
	const params = new URLSearchParams({ reason });
	if (returnTo) params.set('returnTo', returnTo);
	return `/auth/failed?${params}`;
}
