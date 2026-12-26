// `endRefreshChain` over a stubbed network: which provider it sends a refresh token to, how, and
// what its failure says.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const env: Record<string, string> = {
	OIDC_ISSUER: 'https://as.test',
	OIDC_CLIENT_ID: 'temper-ui',
	OIDC_PUBLIC_CLIENT: 'true',
	OIDC_DISCOVERY_URL: 'https://as.test/.well-known/oauth-authorization-server',
	APP_URL: 'https://app.test',
};
vi.mock('$env/dynamic/private', () => ({ env }));

const TOKEN = 'rt-never-in-a-url-or-message';

interface Sent {
	url: string;
	init?: RequestInit;
}

function stubNetwork(discoveryDoc: Record<string, unknown>, endSession: () => Response) {
	const sent: Sent[] = [];
	vi.stubGlobal(
		'fetch',
		vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
			const url = String(input);
			sent.push({ url, init });
			return url.includes('/.well-known/') ? Response.json(discoveryDoc) : endSession();
		}),
	);
	return sent;
}

const TEMPER_AS = {
	authorization_endpoint: 'https://as.test/oauth/authorize',
	token_endpoint: 'https://as.test/oauth/token',
	end_session_endpoint: 'https://as.test/oauth/logout',
	temper_end_session_ends_refresh_chain: true,
};

async function load() {
	vi.resetModules();
	return import('./oidc');
}

beforeEach(() => {
	vi.unstubAllGlobals();
});
afterEach(() => {
	vi.unstubAllGlobals();
});

describe('endRefreshChain', () => {
	it('posts the token in the body to an issuer that advertises it, with a timeout', async () => {
		const sent = stubNetwork(TEMPER_AS, () => new Response(null, { status: 204 }));
		const { endRefreshChain } = await load();

		await endRefreshChain(TOKEN);

		const post = sent.find((s) => s.init?.method === 'POST');
		expect(post?.url).toBe('https://as.test/oauth/logout');
		expect(sent.every((s) => !s.url.includes(TOKEN))).toBe(true);
		expect(Object.fromEntries(new URLSearchParams(String(post?.init?.body)))).toEqual({
			client_id: 'temper-ui',
			refresh_token: TOKEN,
		});
		expect(post?.init?.signal).toBeInstanceOf(AbortSignal);
	});

	it('sends no token to an issuer that does not advertise it', async () => {
		const { temper_end_session_ends_refresh_chain: _, ...auth0Like } = TEMPER_AS;
		const sent = stubNetwork(auth0Like, () => new Response(null, { status: 204 }));
		const { endRefreshChain } = await load();

		await endRefreshChain(TOKEN);

		expect(sent).toHaveLength(1);
		expect(sent.filter((s) => s.init?.method === 'POST')).toEqual([]);
		expect(sent.every((s) => !s.url.includes(TOKEN))).toBe(true);
	});

	it('throws on a refusal, and the error does not carry the token', async () => {
		stubNetwork(TEMPER_AS, () => new Response('nope', { status: 503 }));
		const { endRefreshChain } = await load();

		const err = await endRefreshChain(TOKEN).then(
			() => null,
			(e: unknown) => e as Error,
		);
		expect(err?.message).toMatch(/503/);
		expect(err?.message).not.toContain(TOKEN);
	});
});
