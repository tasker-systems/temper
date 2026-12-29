// Moving between pages runs the page's load without the layout's, so each page load under (app)
// answers a request without a usable sign-in itself: no read goes out without a token.
import { beforeEach, describe, expect, it, vi } from 'vitest';

const fetched = vi.fn(async () => new Response('', { status: 500 }));
vi.stubGlobal('fetch', fetched);
beforeEach(() => fetched.mockClear());

const pages = import.meta.glob<{ load?: (event: unknown) => unknown }>('./**/+page.server.ts');

describe.each(Object.entries(pages))('%s', (_path, importPage) => {
	const load = async (signInProblem: string | null) => {
		const page = await importPage();
		const url = new URL('https://app.test/vault/all?tasks=24&q=x');
		const params = { owner: '@me', context: 'c', ident: 'i', team: '+t', doc_type: 'task' };
		const nobody = { user: null, accessToken: null, profile: null, entitlements: null };
		const event = { url, params, locals: { ...nobody, signInProblem }, parent: async () => ({}) };
		return Promise.resolve()
			.then(() => page.load?.(event))
			.then(
				() => null,
				(thrown: { status?: number; location?: string; body?: unknown }) => thrown,
			);
	};

	it('answers for itself when there is no sign-in to read with', async () => {
		const unavailable = await load('unavailable');
		const over = await load(null);
		expect(fetched).not.toHaveBeenCalled();
		// A page that only forwards to another address has nothing to read, and the other page answers.
		if (unavailable?.location?.match(/^\/(vault|graph)\//)) return;
		expect(unavailable).toMatchObject({ status: 503, body: { signIn: 'sign-in' } });
		expect(over?.location).toMatch(/^\/auth\/login\?returnTo=/);
	});
});
