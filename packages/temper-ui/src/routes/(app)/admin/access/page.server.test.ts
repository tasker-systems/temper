// Deciding a request while the sign-in cannot be confirmed: said on the page, not answered with a
// redirect to sign in, which would lose the decision note.
import { expect, it } from 'vitest';
import { actions } from './+page.server';

it.each(['approve', 'reject'] as const)(
	'%s says the sign-in could not be renewed',
	async (name) => {
		const form = new FormData();
		form.set('id', 'r1');
		const result = await (actions[name] as (e: unknown) => Promise<unknown>)({
			request: new Request('https://app.test/admin/access', { method: 'POST', body: form }),
			locals: { user: null, accessToken: null, signInProblem: 'unavailable' },
		});
		expect(result).toMatchObject({
			status: 503,
			data: { error: expect.stringMatching(/could not renew your sign-in/) },
		});
	},
);
