// /auth/failed: what a reader whose sign-in did not finish is told, from the address alone.
import { render, screen } from '@testing-library/svelte';
import { describe, expect, it } from 'vitest';
import { load } from './+page.server';
import FailedPage from './+page.svelte';

async function show(search: string, user: unknown = null) {
	const data = await (load as unknown as (e: unknown) => Promise<Record<string, unknown>>)({
		locals: { user },
		url: new URL(`https://app.test/auth/failed${search}`),
	});
	return render(FailedPage, { data } as never);
}
const link = () => screen.getByRole('link');

describe('/auth/failed', () => {
	it.each([
		['refused', /cancelled or refused/],
		['unavailable', /not available right now/],
		['lost', /can no longer be finished/],
		['failed', /did not finish/],
	])('says why (%s) and offers the sign-in again', async (reason, title) => {
		await show(`?reason=${reason}&returnTo=%2Fgraph%2F%40me`);
		expect(screen.getByRole('heading').textContent).toMatch(title);
		expect(link().textContent).toBe('Sign in again');
		expect(link().getAttribute('href')).toBe('/auth/login?returnTo=%2Fgraph%2F%40me');
	});

	it.each(['', '?reason=constructor', '?reason=%3Cb%3Ehello%3C%2Fb%3E&error_description=hello'])(
		'shows only our own words for %s',
		async (search) => {
			const { container } = await show(search);
			expect(screen.getByRole('heading').textContent).toBe('Sign-in did not finish');
			expect(container.textContent).not.toContain('hello');
		},
	);

	it('never offers a way off this site', async () => {
		await show('?reason=failed&returnTo=https%3A%2F%2Fother.test%2F');
		expect(link().getAttribute('href')).toBe('/auth/login?returnTo=%2Fvault');
	});

	it('lets a reader another tab has signed in continue', async () => {
		await show('?reason=lost&returnTo=%2Fvault%2Fall', { sub: 'me' });
		expect(link().textContent).toBe('Continue to Temper');
		expect(link().getAttribute('href')).toBe('/vault/all');
	});
});
