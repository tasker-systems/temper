// What the token endpoint's answers mean: a refusal of this grant ends something, and every other
// failure is asked again.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

vi.mock('$env/dynamic/private', () => ({
	env: {
		OIDC_ISSUER: 'https://as.test',
		OIDC_CLIENT_ID: 'temper-ui',
		OIDC_PUBLIC_CLIENT: 'true',
		APP_URL: 'https://app.test',
	},
}));

let answer: () => Response;
let signals: (AbortSignal | null | undefined)[];

beforeEach(() => {
	vi.resetModules();
	signals = [];
	vi.stubGlobal(
		'fetch',
		vi.fn(async (input: unknown, init?: RequestInit) => {
			signals.push(init?.signal);
			return String(input).includes('/.well-known/')
				? Response.json({
						authorization_endpoint: 'https://as.test/authorize',
						token_endpoint: 'https://as.test/token',
					})
				: answer();
		}),
	);
});
afterEach(() => vi.unstubAllGlobals());

async function refused(response: Response): Promise<boolean> {
	answer = () => response;
	const { refreshAccessToken, isGrantRefused } = await import('./oidc');
	const thrown = await refreshAccessToken('rt').then(
		() => null,
		(err: unknown) => err,
	);
	expect(thrown).toBeInstanceOf(Error);
	return isGrantRefused(thrown);
}

describe('isGrantRefused', () => {
	it.each([
		['invalid_grant', 400],
		['invalid_grant', 403],
		['access_denied', 403],
		['login_required', 400],
	])('reads %s (%i) as a refusal', async (error, status) => {
		expect(await refused(Response.json({ error }, { status }))).toBe(true);
	});

	it.each([
		['this deployment is refused', Response.json({ error: 'invalid_client' }, { status: 401 })],
		['the provider is rate limiting', Response.json({ error: 'too_many' }, { status: 429 })],
		['a body that is not JSON', new Response('<html>', { status: 400 })],
		['a server error', new Response('', { status: 502 })],
		['a success without an access token', Response.json({ token_type: 'Bearer' })],
	])('does not when %s', async (_why, response) => {
		expect(await refused(response)).toBe(false);
	});
});

it.each([
	['a number', 3600, 3600],
	['a string', '3600', 3600],
	['nothing', undefined, 300],
])('reads a lifetime stated as %s', async (_how, expires_in, seconds) => {
	answer = () => Response.json({ access_token: 'at', expires_in });
	const { refreshAccessToken } = await import('./oidc');
	expect((await refreshAccessToken('rt')).expires_in).toBe(seconds);
});

it('bounds how long the provider may take to answer', async () => {
	answer = () => Response.json({ access_token: 'at', expires_in: 60 });
	const { refreshAccessToken } = await import('./oidc');
	await refreshAccessToken('rt');
	expect(signals).toHaveLength(2);
	for (const signal of signals) expect(signal).toBeInstanceOf(AbortSignal);
});
