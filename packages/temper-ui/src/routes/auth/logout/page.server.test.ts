// Sign-out is a POST, behind the UI's origin guard, so a cross-site link or image cannot sign
// anyone out. A GET only shows the button. The POST clears the session cookie whatever happens,
// asks the authorization server to end the refresh chain when it supports that, and moves on to
// the provider's end-session address.
import { beforeEach, describe, expect, it, vi } from 'vitest';

const LOGOUT_URL = 'https://as.test/oauth/logout?post_logout_redirect_uri=https%3A%2F%2Fapp.test';
const TOKEN = 'rt-the-session-holds';

const endRefreshChain = vi.fn(async (_token: string) => {});
const logoutUrl = vi.fn(async (_returnTo: string) => LOGOUT_URL);
vi.mock('$lib/server/oidc', () => ({
	APP_BASE_URL: 'https://app.test',
	endRefreshChain: (token: string) => endRefreshChain(token),
	logoutUrl: (returnTo: string) => logoutUrl(returnTo),
}));

let session: { refreshToken: string | null } | null = null;
const endBrowserSession = vi.fn((_cookies: unknown, _session: unknown) => {});
vi.mock('$lib/server/session', () => ({
	readSession: async () => session,
	signOut: (cookies: unknown, ended: unknown) => endBrowserSession(cookies, ended),
}));

const { actions, load } = await import('./+page.server');

type ActionEvent = Parameters<(typeof actions)['default']>[0];

function signOut() {
	return actions.default({ cookies: {} } as unknown as ActionEvent);
}

beforeEach(() => {
	session = { refreshToken: TOKEN };
	endRefreshChain.mockReset();
	endRefreshChain.mockImplementation(async () => {});
	logoutUrl.mockReset();
	logoutUrl.mockImplementation(async () => LOGOUT_URL);
	endBrowserSession.mockClear();
});

describe('GET /auth/logout', () => {
	it('signs nobody out', async () => {
		await (load as unknown as () => Promise<unknown>)();
		expect(endBrowserSession).not.toHaveBeenCalled();
		expect(endRefreshChain).not.toHaveBeenCalled();
	});
});

describe('POST /auth/logout', () => {
	it('clears the session, ends the refresh chain it held, and continues to the end-session address', async () => {
		const result = await signOut();
		expect(endBrowserSession).toHaveBeenCalledTimes(1);
		// Named, so that a refresh still in flight cannot bring it back.
		expect(endBrowserSession.mock.calls[0][1]).toBe(session);
		expect(endRefreshChain).toHaveBeenCalledWith(TOKEN);
		expect(logoutUrl).toHaveBeenCalledWith('https://app.test');
		expect(result).toEqual({ continueTo: LOGOUT_URL });
	});

	it('clears the session before asking the provider anything', async () => {
		await signOut();
		const cleared = endBrowserSession.mock.invocationCallOrder[0];
		expect(cleared).toBeLessThan(endRefreshChain.mock.invocationCallOrder[0]);
		expect(cleared).toBeLessThan(logoutUrl.mock.invocationCallOrder[0]);
	});

	it('finishes signing out when the authorization server does not answer, and never logs the token', async () => {
		const logged = vi.spyOn(console, 'error').mockImplementation(() => {});
		endRefreshChain.mockRejectedValue(new Error('The operation was aborted due to timeout'));
		try {
			const result = await signOut();
			expect(endBrowserSession).toHaveBeenCalledTimes(1);
			expect(result).toEqual({ continueTo: LOGOUT_URL });
			expect(logged).toHaveBeenCalled();
			expect(JSON.stringify(logged.mock.calls)).not.toContain(TOKEN);
		} finally {
			logged.mockRestore();
		}
	});

	it('asks nothing of the authorization server when there is no refresh token', async () => {
		session = { refreshToken: null };
		await signOut();
		session = null;
		await signOut();
		expect(endRefreshChain).not.toHaveBeenCalled();
		expect(endBrowserSession).toHaveBeenCalledTimes(2);
	});

	it('finishes signing out within one 5 s budget when the provider never answers', async () => {
		const logged = vi.spyOn(console, 'error').mockImplementation(() => {});
		vi.useFakeTimers();
		try {
			endRefreshChain.mockImplementation(() => new Promise<void>(() => {}));
			logoutUrl.mockImplementationOnce(() => new Promise<string>(() => {}));
			let settled: unknown;
			const pending = (async () => {
				settled = await signOut();
			})();
			// The whole provider portion shares one 5 s budget: not over before it, over at it.
			await vi.advanceTimersByTimeAsync(4999);
			expect(settled).toBeUndefined();
			await vi.advanceTimersByTimeAsync(1);
			expect(settled).toEqual({ continueTo: 'https://app.test' });
			await pending;
			expect(settled).toEqual({ continueTo: 'https://app.test' });
			expect(endBrowserSession).toHaveBeenCalledTimes(1);
			expect(JSON.stringify(logged.mock.calls)).not.toContain(TOKEN);
		} finally {
			vi.useRealTimers();
			logged.mockRestore();
		}
	});

	it('lands the user home when the end-session address cannot be resolved', async () => {
		const logged = vi.spyOn(console, 'error').mockImplementation(() => {});
		logoutUrl.mockRejectedValueOnce(new Error('OIDC discovery failed (503)'));
		try {
			expect(await signOut()).toEqual({ continueTo: 'https://app.test' });
			expect(endBrowserSession).toHaveBeenCalledTimes(1);
		} finally {
			logged.mockRestore();
		}
	});
});
