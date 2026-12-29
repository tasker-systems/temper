// The gate every page that needs an account passes: who is sent to sign in, and who is shown an
// error instead because signing in again would only bring them back.
import { describe, expect, it } from 'vitest';
import { requireAccount } from './account';

const url = new URL('https://app.test/vault?tasks=24');
const signedIn = {
	user: { sub: 'u', email: null, name: null, picture: null },
	accessToken: 'at',
	profile: { id: 'p' },
	entitlements: { system_access: true },
	signInProblem: null,
};
const nobody = { user: null, accessToken: null, profile: null, entitlements: null };

function gate(locals: object): Record<string, unknown> {
	try {
		return { account: requireAccount(locals as App.Locals, url) };
	} catch (thrown) {
		return thrown as Record<string, unknown>;
	}
}

describe('requireAccount', () => {
	it('hands over the account of a confirmed sign-in', () => {
		expect(gate(signedIn).account).toMatchObject({ accessToken: 'at', profile: { id: 'p' } });
	});

	it('sends a reader with no session to sign in, and back here', () => {
		expect(gate({ ...nobody, signInProblem: null })).toMatchObject({
			status: 303,
			location: '/auth/login?returnTo=%2Fvault%3Ftasks%3D24',
		});
	});

	it.each([
		['the profile could not be read', { ...signedIn, profile: null, entitlements: null }, 'retry'],
		['the session could not be refreshed', nobody, 'sign-in'],
	])('shows an error with a retry when %s', (_why, locals, signIn) => {
		const shown = gate({ ...locals, signInProblem: 'unavailable' });
		expect(shown).toMatchObject({ status: 503, body: { signIn } });
		expect(shown.location).toBeUndefined();
	});

	it('stops at an error when a sign-in that just finished was not accepted', () => {
		const shown = gate({ ...nobody, signInProblem: 'rejected' });
		expect(shown).toMatchObject({ status: 403, body: { signIn: 'sign-in' } });
		expect(shown.location).toBeUndefined();
	});
});
