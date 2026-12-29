// A sign-in from start to finish through the real login and callback handlers and the real cookies,
// with the provider stood in for: several tabs at once, and every way it can fail.
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { Browser } from '../../test/browser';

vi.mock('$env/static/private', () => ({ SESSION_SECRET: 'a-test-secret' }));

class Refusal extends Error {}
const exchangeCode = vi.fn();
const authorizeUrl = vi.fn();
vi.mock('$lib/server/oidc', () => ({
	authorizeUrl: (state: string) => authorizeUrl(state),
	exchangeCode: (code: string, verifier: string) => exchangeCode(code, verifier),
	identityClaimsFromTokens: () => ({ sub: 'me', iat: 1 }),
	isGrantRefused: (err: unknown) => err instanceof Refusal,
}));

const { GET: login } = await import('./login/+server');
const { GET: callback } = await import('./callback/+server');
const { readSession } = await import('$lib/server/session');

let browser: Browser;
beforeEach(() => {
	browser = new Browser();
	exchangeCode.mockReset().mockResolvedValue({ access_token: 'at', expires_in: 60 });
	authorizeUrl.mockReset().mockImplementation(async (s: string) => `https://idp.test/?state=${s}`);
	vi.spyOn(console, 'warn').mockImplementation(() => {});
	vi.spyOn(console, 'error').mockImplementation(() => {});
});

async function visit(handler: unknown, path: string, from = browser): Promise<URL> {
	const { cookies, land } = from.send();
	const event = { url: new URL(path, 'https://app.test'), cookies, locals: { user: null } };
	const location = await (handler as (e: unknown) => Promise<never>)(event).catch(
		(thrown: { location: string }) => thrown.location,
	);
	land();
	return new URL(location, 'https://app.test');
}

const start = async (returnTo = '/vault') =>
	(await visit(login, `/auth/login?returnTo=${encodeURIComponent(returnTo)}`)).searchParams.get(
		'state',
	) as string;
const finish = (state: string, query = 'code=c', from = browser) =>
	visit(callback, `/auth/callback?state=${state}&${query}`, from);
const session = () => readSession(browser.send().cookies);
const pending = () => [...browser.jar.keys()].filter((name) => name.startsWith('temper_pkce_'));

describe('sign-ins in several tabs', () => {
	it.each(['in the order they started', 'in the other order'])('all finish, %s', async (order) => {
		const tabs = [
			{ state: await start('/graph/@me'), headed: '/graph/@me' },
			{ state: await start('/vault/all'), headed: '/vault/all' },
		];
		if (order === 'in the other order') tabs.reverse();
		for (const { state, headed } of tabs) {
			expect((await finish(state)).pathname).toBe(headed);
		}
		const verifiers = exchangeCode.mock.calls.map(([, verifier]) => verifier);
		expect(new Set(verifiers).size).toBe(2);
		expect(await session()).toMatchObject({ accessToken: 'at' });
		expect(pending()).toEqual([]);
	});

	it('keep the most recent five', async () => {
		const states = [];
		for (let i = 0; i < 6; i++) states.push(await start());
		expect(pending()).toHaveLength(5);
		expect((await finish(states[0])).searchParams.get('reason')).toBe('lost');
		expect((await finish(states[1])).pathname).toBe('/vault');
	});

	it('is not finished in another browser', async () => {
		const state = await start();
		const landed = await finish(state, 'code=c', new Browser());
		expect(landed.searchParams.get('reason')).toBe('lost');
		expect(exchangeCode).not.toHaveBeenCalled();
	});
});

describe('a sign-in that fails', () => {
	it.each([
		['error=access_denied', 'refused'],
		['error=temporarily_unavailable', 'unavailable'],
		['error=server_error', 'unavailable'],
		['error=anything', 'failed'],
		['', 'failed'],
	])('with "%s" lands on the page that says so', async (query, reason) => {
		const state = await start('/graph/@me');
		const landed = await finish(state, `${query}&error_description=SECRET-TEXT`);
		expect(landed.pathname).toBe('/auth/failed');
		expect(Object.fromEntries(landed.searchParams)).toEqual({ reason, returnTo: '/graph/@me' });
		expect(await session()).toBeNull();
	});

	it.each([
		['refuses the code', new Refusal('invalid_grant'), 'lost'],
		['does not answer', new TypeError('fetch failed'), 'unavailable'],
	])('because the provider %s says so', async (_why, thrown, reason) => {
		exchangeCode.mockRejectedValue(thrown);
		const landed = await finish(await start());
		expect(landed.pathname).toBe('/auth/failed');
		expect(landed.searchParams.get('reason')).toBe(reason);
	});

	it('before it leaves this site does not send the reader round again', async () => {
		authorizeUrl.mockRejectedValue(new Error('OIDC discovery failed (503)'));
		const landed = await visit(login, '/auth/login?returnTo=%2Fvault%2Fall');
		expect(landed.pathname).toBe('/auth/failed');
		expect(Object.fromEntries(landed.searchParams)).toEqual({
			reason: 'unavailable',
			returnTo: '/vault/all',
		});
		expect(pending()).toEqual([]);
	});
});
