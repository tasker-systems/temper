/**
 * What happens to a signed-in reader's session, through the real `handle` hook, the real session
 * cookies and the real refresh: only the network is stood in for.
 *
 * The provider here rotates refresh tokens as temper's own authorization server does: each is
 * accepted once. A second server instance is the same code loaded again, sharing no memory.
 */
import { createHash } from 'node:crypto';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { SessionData } from '$lib/server/session';
import { Browser } from './test/browser';

vi.mock('$env/static/private', () => ({ SESSION_SECRET: 'a-test-secret' }));
vi.mock('$env/dynamic/private', () => ({
	env: {
		OIDC_ISSUER: 'https://as.test',
		OIDC_CLIENT_ID: 'ui',
		OIDC_PUBLIC_CLIENT: 'true',
		APP_URL: 'https://app.test',
		API_BASE_URL: 'https://api.test',
	},
}));
vi.mock('$lib/server/telemetry/register', () => ({}));
vi.mock('$lib/server/telemetry/request-span', () => ({
	traceRequest: (_event: unknown, run: () => unknown) => run(),
}));

const START = Date.UTC(2027, 0, 1) / 1000;
const TTL = 900;

type Answer = () => Response | Promise<Response>;
const oauthError =
	(error: string, status = 400) =>
	() =>
		Response.json({ error }, { status });

/** The refresh tokens the provider still accepts. */
let live: Set<string>;
/** Seconds a renewed access token lives. */
let ttl: number;
let presented: string[];
/** Answers that replace the provider's or the API's own, when a test sets them. */
let tokenAnswer: Answer | null;
let discoveryAnswer: Answer | null;
let profileAnswer: Answer | null;
let profileTokens: string[];
/** Resolves when the token endpoint may answer. */
let gate: Promise<void>;
/** What the provider does when it is asked to end the refresh chain. */
let endSessionAsked: () => Promise<void>;

const PROFILE = { id: 'p1', display_name: 'Reader', entitlements: { system_access: true } };

async function network(input: string | URL | Request, init?: RequestInit): Promise<Response> {
	const url = String(input instanceof Request ? input.url : input);
	if (url.endsWith('/.well-known/openid-configuration')) {
		if (discoveryAnswer) return discoveryAnswer();
		return Response.json({
			authorization_endpoint: 'https://as.test/oauth/authorize',
			token_endpoint: 'https://as.test/oauth/token',
			end_session_endpoint: 'https://as.test/oauth/logout',
			temper_end_session_ends_refresh_chain: true,
		});
	}
	if (url === 'https://as.test/oauth/token') {
		const token = new URLSearchParams(String(init?.body)).get('refresh_token') ?? '';
		presented.push(token);
		await gate;
		if (tokenAnswer) return tokenAnswer();
		if (!live.delete(token)) return oauthError('invalid_grant')();
		live.add(`${token}+`);
		return Response.json({
			access_token: `access-for-${token}+`,
			refresh_token: `${token}+`,
			expires_in: ttl,
			token_type: 'Bearer',
		});
	}
	if (url === 'https://as.test/oauth/logout') {
		await endSessionAsked();
		return new Response(null, { status: 204 });
	}
	if (url === 'https://api.test/api/profile') {
		profileTokens.push(new Headers(init?.headers).get('authorization') ?? '');
		return profileAnswer ? profileAnswer() : Response.json(PROFILE);
	}
	throw new Error(`unexpected request to ${url}`);
}

/** A server instance: its own copy of every module, so its own memory. */
async function instance() {
	vi.resetModules();
	const { handle } = await import('./hooks.server');
	const session = await import('$lib/server/session');
	const { actions } = await import('./routes/auth/logout/+page.server');
	const start = (browser: Browser, path = '/vault', routeId = '/(app)/vault') => {
		const { cookies, land, changes } = browser.send();
		const url = new URL(`https://app.test${path}`);
		const event = { url, request: new Request(url), cookies, locals: {}, route: { id: routeId } };
		const done = Promise.resolve(
			handle({ event, resolve: async () => new Response('page') } as never),
		).then(() => event.locals as App.Locals);
		return { done, land, changes };
	};
	return {
		session,
		start,
		/** One request, answered and landed before anything else happens. */
		visit: async (browser: Browser, path?: string) => {
			const request = start(browser, path);
			const locals = await request.done;
			request.land();
			return { locals, changes: request.changes };
		},
		/** The sign-out button, pressed and its response landed. */
		signOut: async (browser: Browser) => {
			const { cookies, land } = browser.send();
			await actions.default({ cookies } as unknown as Parameters<typeof actions.default>[0]);
			land();
		},
		signIn: async (browser: Browser, over: Partial<SessionData> = {}) => {
			const { cookies, land } = browser.send();
			await session.writeSession(cookies, sessionFor('rt', over));
			land();
		},
	};
}

function sessionFor(refreshToken: string, over: Partial<SessionData> = {}): SessionData {
	return {
		accessToken: `access-for-${refreshToken}`,
		refreshToken,
		idTokenClaims: { sub: refreshToken, iat: START - 86_400, exp: START },
		expiresAt: START + TTL,
		signedInAt: START - 86_400,
		...over,
	};
}

/** Seconds of the access token left when a request arrives. */
const left = (seconds: number) => ({ expiresAt: START + seconds });

let logged: ReturnType<typeof vi.spyOn>;
let browser: Browser;

beforeEach(() => {
	vi.useFakeTimers({ toFake: ['Date'], now: START * 1000 });
	live = new Set(['rt']);
	ttl = TTL;
	presented = [];
	profileTokens = [];
	tokenAnswer = null;
	discoveryAnswer = null;
	profileAnswer = null;
	gate = Promise.resolve();
	endSessionAsked = async () => {};
	browser = new Browser();
	vi.stubGlobal('fetch', vi.fn(network));
	logged = vi.spyOn(console, 'error').mockImplementation(() => {});
});
afterEach(() => {
	vi.useRealTimers();
	vi.unstubAllGlobals();
	vi.restoreAllMocks();
});

/** What any later request finds: the session as the browser and a cold instance see it. */
async function laterVisit() {
	return (await (await instance()).visit(browser)).locals;
}

describe('a refresh the provider does not answer', () => {
	const failures: [string, () => void][] = [
		['a 500', () => (tokenAnswer = () => new Response('boom', { status: 500 }))],
		[
			'a 503 naming an OAuth error',
			() => (tokenAnswer = oauthError('temporarily_unavailable', 503)),
		],
		['a 429', () => (tokenAnswer = () => new Response('slow down', { status: 429 }))],
		[
			'a 403 that is not an OAuth answer',
			() => (tokenAnswer = () => new Response('<html>', { status: 403 })),
		],
		[
			'a refusal of this deployment, not of the session',
			() => (tokenAnswer = oauthError('invalid_client', 401)),
		],
		[
			'a timeout',
			() => (tokenAnswer = () => Promise.reject(new DOMException('late', 'TimeoutError'))),
		],
		['a network error', () => (tokenAnswer = () => Promise.reject(new TypeError('fetch failed')))],
		['a success without a token', () => (tokenAnswer = () => Response.json({}))],
		['discovery failing', () => (discoveryAnswer = () => new Response('', { status: 502 }))],
	];

	it.each(failures)(
		'keeps the session through %s, and picks it up again after',
		async (_why, fail) => {
			const server = await instance();
			await server.signIn(browser, left(-10));
			fail();
			const { locals, changes } = await server.visit(browser);
			expect(locals).toMatchObject({ user: null, accessToken: null, signInProblem: 'unavailable' });
			expect([...changes]).toEqual([]);

			tokenAnswer = null;
			discoveryAnswer = null;
			const after = await server.visit(browser);
			expect(after.locals).toMatchObject({ accessToken: 'access-for-rt+', signInProblem: null });
		},
	);

	it('serves the request with the access token it has while that is still good', async () => {
		const server = await instance();
		await server.signIn(browser, left(30));
		tokenAnswer = () => new Response('', { status: 500 });
		const { locals, changes } = await server.visit(browser);
		expect(locals).toMatchObject({ accessToken: 'access-for-rt', signInProblem: null });
		expect(locals.profile).not.toBeNull();
		expect([...changes]).toEqual([]);
	});
});

describe('a refresh the provider refuses', () => {
	it.each([
		['invalid_grant', 400],
		// Auth0 answers a dead refresh token with 403.
		['invalid_grant', 403],
	])('ends the session once the access token has expired (%s, %i)', async (error, status) => {
		const server = await instance();
		await server.signIn(browser, left(-10));
		tokenAnswer = oauthError(error, status);
		const { locals } = await server.visit(browser);
		expect(locals).toMatchObject({ user: null, accessToken: null, signInProblem: null });

		// It is over for good: no instance asks the provider about it again.
		tokenAnswer = null;
		presented = [];
		expect(await laterVisit()).toMatchObject({ user: null, signInProblem: null });
		expect(presented).toEqual([]);
	});

	it('keeps using the access token until it expires, without presenting the token again', async () => {
		const server = await instance();
		await server.signIn(browser, left(30));
		tokenAnswer = oauthError('invalid_grant');
		expect((await server.visit(browser)).locals.accessToken).toBe('access-for-rt');
		expect((await laterVisit()).accessToken).toBe('access-for-rt');
		expect(presented).toEqual(['rt']);

		vi.setSystemTime((START + 31) * 1000);
		expect(await laterVisit()).toMatchObject({ user: null, signInProblem: null });
		expect(presented).toEqual(['rt']);
	});

	it('ends an expired session that has no refresh token, and not before it expires', async () => {
		const server = await instance();
		await server.signIn(browser, { ...left(30), refreshToken: null });
		expect((await server.visit(browser)).locals.accessToken).toBe('access-for-rt');
		vi.setSystemTime((START + 31) * 1000);
		expect((await server.visit(browser)).locals).toMatchObject({ user: null, signInProblem: null });
	});
});

describe('requests that refresh at the same time', () => {
	it('share one refresh within an instance', async () => {
		const server = await instance();
		await server.signIn(browser, left(-10));
		const requests = [server.start(browser), server.start(browser), server.start(browser)];
		for (const request of requests) {
			expect((await request.done).accessToken).toBe('access-for-rt+');
		}
		expect(presented).toEqual(['rt']);
	});

	it('reuse the answer for a request sent before the renewed cookie arrived, for a while', async () => {
		const server = await instance();
		await server.signIn(browser, left(-10));
		await server.start(browser).done;
		vi.setSystemTime((START + 9) * 1000);
		expect((await server.start(browser).done).accessToken).toBe('access-for-rt+');
		expect(presented).toEqual(['rt']);
		vi.setSystemTime((START + 11) * 1000);
		await server.start(browser).done;
		expect(presented).toEqual(['rt', 'rt']);
	});

	it('never share across sessions', async () => {
		live.add('other');
		const server = await instance();
		const otherBrowser = new Browser();
		await server.signIn(browser, left(-10));
		await server.signIn(otherBrowser, { ...sessionFor('other'), ...left(-10) });
		const [mine, theirs] = await Promise.all([
			server.start(browser).done,
			server.start(otherBrowser).done,
		]);
		expect(mine).toMatchObject({ accessToken: 'access-for-rt+', user: { sub: 'rt' } });
		expect(theirs).toMatchObject({ accessToken: 'access-for-other+', user: { sub: 'other' } });
	});

	// On two instances the provider refuses one of them. Whichever response lands last, and whether or
	// not the access token had expired, the browser is left holding the winner's session.
	for (const seconds of [30, -10]) {
		for (const order of ['winner lands first', 'loser lands first']) {
			it(`on two instances leave the winner's session, ${seconds}s from expiry: ${order}`, async () => {
				const [first, second] = [await instance(), await instance()];
				await first.signIn(browser, left(seconds));
				const [winner, loser] = [first.start(browser), second.start(browser)];
				await winner.done;
				await loser.done;
				expect(presented).toEqual(['rt', 'rt']);
				const landing = order === 'winner lands first' ? [winner, loser] : [loser, winner];
				for (const response of landing) response.land();

				const later = await laterVisit();
				expect(later).toMatchObject({ accessToken: 'access-for-rt+', user: { sub: 'rt' } });
				expect(presented).toEqual(['rt', 'rt']);
			});
		}
	}
});

describe('signing out', () => {
	it('wins over a refresh still in flight, whose cookie lands afterwards', async () => {
		const server = await instance();
		await server.signIn(browser, left(-10));
		let answer = () => {};
		gate = new Promise((resolve) => {
			answer = resolve;
		});
		const slow = server.start(browser);

		const { cookies, land } = browser.send();
		server.session.signOut(cookies, await server.session.readSession(cookies));
		land();
		answer();
		await slow.done;
		slow.land();

		expect(browser.jar.has('temper_session')).toBe(true);
		expect(await laterVisit()).toMatchObject({ user: null, accessToken: null });
		expect(profileTokens).toHaveLength(1);

		// And the next sign-in is not held to it.
		await server.signIn(browser, {
			idTokenClaims: { sub: 'rt', iat: START, exp: START + TTL },
			signedInAt: START,
		});
		expect((await laterVisit()).user).not.toBeNull();
	});

	// A later request that still carries the session's cookie, and no record of the sign-out, is
	// answered by the provider and not from this instance's memory.
	it.each<[string, 'in flight' | 'answered' | 'landed']>([
		['still in flight', 'in flight'],
		['answered, its cookie not yet landed', 'answered'],
		['whose renewed cookie the browser holds', 'landed'],
	])('stops the reuse of a refresh %s', async (_what, progress) => {
		const server = await instance();
		await server.signIn(browser, left(-10));
		const copy = new Browser();
		for (const [name, value] of browser.jar) copy.jar.set(name, value);
		let answer = () => {};
		if (progress === 'in flight') {
			gate = new Promise((resolve) => {
				answer = resolve;
			});
		}
		const refreshing = server.start(browser);
		if (progress === 'in flight') await vi.waitFor(() => expect(presented).toEqual(['rt']));
		else await refreshing.done;
		if (progress === 'landed') refreshing.land();

		await server.signOut(browser);
		const late = server.start(copy);
		answer();
		// The request that was waiting is still answered.
		expect((await refreshing.done).accessToken).toBe('access-for-rt+');
		expect(await late.done).toMatchObject({ user: null, accessToken: null });
		expect(presented).toEqual(['rt', 'rt']);
	});

	it('stops the reuse at once, not only when the provider has answered', async () => {
		const server = await instance();
		await server.signIn(browser, left(-10));
		const copy = new Browser();
		for (const [name, value] of browser.jar) copy.jar.set(name, value);
		await server.start(browser).done;
		endSessionAsked = async () => {
			expect((await server.start(copy).done).user).toBeNull();
		};
		await server.signOut(browser);
		expect(presented).toEqual(['rt', 'rt']);
	});

	it('stops the reuse of a refresh that began before the provider ended the chain', async () => {
		const server = await instance();
		await server.signIn(browser, left(-10));
		const copy = new Browser();
		for (const [name, value] of browser.jar) copy.jar.set(name, value);
		endSessionAsked = async () => {
			expect((await server.start(copy).done).accessToken).toBe('access-for-rt+');
			live.clear();
		};
		await server.signOut(browser);
		expect(presented).toEqual(['rt']);
		expect(await server.start(copy).done).toMatchObject({ user: null, accessToken: null });
		expect(presented).toEqual(['rt', 'rt']);
	});

	it.each([
		['newest', 2],
		['oldest', 0],
	])(
		'stops the reuse of every renewal in the line, signed out from the %s',
		async (_which, held) => {
			const server = await instance();
			// Access tokens so short that each is due for renewal at once.
			await server.signIn(browser, left(-10));
			const stages: Browser[] = [];
			const keep = () => {
				const stage = new Browser();
				for (const [name, value] of browser.jar) stage.jar.set(name, value);
				stages.push(stage);
			};
			ttl = 30;
			keep();
			for (let i = 0; i < 2; i++) {
				await server.visit(browser);
				keep();
			}
			expect(presented).toEqual(['rt', 'rt+']);
			await server.signOut(stages[held]);
			presented = [];
			for (const token of ['rt', 'rt+']) {
				const stage = new Browser();
				const { cookies, land } = stage.send();
				await server.session.writeSession(cookies, sessionFor(token, left(-10)));
				land();
				expect((await server.start(stage).done).user).toBeNull();
			}
			expect(presented).toEqual(['rt', 'rt+']);
		},
	);

	it("leaves other sessions' shared refreshes alone", async () => {
		live.add('other');
		const server = await instance();
		const otherBrowser = new Browser();
		await server.signIn(browser, left(-10));
		await server.signIn(otherBrowser, { ...sessionFor('other'), ...left(-10) });
		await server.start(otherBrowser).done;
		await server.signOut(browser);
		expect((await server.start(otherBrowser).done).accessToken).toBe('access-for-other+');
		expect(presented).toEqual(['other']);
	});

	it('does not refresh the session it is ending', async () => {
		const server = await instance();
		await server.signIn(browser, left(-10));
		await server.start(browser, '/auth/logout', '/auth/logout').done;
		expect(presented).toEqual([]);
	});
});

describe('the profile read', () => {
	const refuse = () =>
		Response.json({ error: { code: 'UNAUTHORIZED', message: 'Unauthorized' } }, { status: 401 });

	it.each<[string, Answer]>([
		['a 500', () => new Response('', { status: 500 })],
		['a network error', () => Promise.reject(new TypeError('fetch failed'))],
		[
			'a 401 that says no token can be checked right now',
			() =>
				Response.json(
					{
						error: {
							code: 'UNAUTHORIZED',
							message: 'Unauthorized: Authentication service unavailable',
						},
					},
					{ status: 401 },
				),
		],
		[
			'a 401 that says the email lookup failed',
			() =>
				Response.json(
					{
						error: {
							code: 'UNAUTHORIZED',
							message: 'Unauthorized: Token missing email claim and userinfo lookup failed',
						},
					},
					{ status: 401 },
				),
		],
	])('failing with %s keeps the session and says so', async (_why, answer) => {
		const server = await instance();
		await server.signIn(browser);
		profileAnswer = answer;
		const { locals, changes } = await server.visit(browser);
		expect(locals).toMatchObject({ profile: null, signInProblem: 'unavailable' });
		expect(locals.user).not.toBeNull();
		expect([...changes]).toEqual([]);
	});

	it('refusing the token ends the session, so the reader is asked to sign in', async () => {
		const server = await instance();
		await server.signIn(browser);
		profileAnswer = refuse;
		expect((await server.visit(browser)).locals).toMatchObject({ user: null, signInProblem: null });
		profileAnswer = null;
		profileTokens = [];
		expect(await laterVisit()).toMatchObject({ user: null, signInProblem: null });
		expect(profileTokens).toEqual([]);
	});

	it('refusing the token of a sign-in that just finished is said, not answered with another', async () => {
		const server = await instance();
		await server.signIn(browser, { signedInAt: START - 299 });
		profileAnswer = refuse;
		expect((await server.visit(browser)).locals).toMatchObject({
			user: null,
			accessToken: null,
			signInProblem: 'rejected',
		});
		vi.setSystemTime((START + 1) * 1000);
		expect((await server.visit(browser)).locals.signInProblem).toBeNull();
	});
});

it('names an ended session without writing any token into a cookie or the log', async () => {
	const server = await instance();
	await server.signIn(browser, left(30));
	tokenAnswer = oauthError('invalid_grant');
	const { changes } = await server.visit(browser);
	const { cookies, land } = browser.send();
	server.session.signOut(cookies, sessionFor('rt'));
	land();
	expect([...changes.keys()]).toEqual(['temper_session_ended']);
	const visible = JSON.stringify([...browser.jar, logged.mock.calls]);
	expect(visible).not.toContain('access-for-rt');
	expect(browser.jar.get('temper_session_ended')).toBe(
		`refresh.${createHash('sha256').update('access-for-rt').digest('base64url')}`,
	);
});
