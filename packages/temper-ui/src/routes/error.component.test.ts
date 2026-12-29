import { render, screen } from '@testing-library/svelte';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { resetAppContext, setPageError } from '../test/app-context';
import ErrorPage from './+error.svelte';
import AppErrorPage from './(app)/+error.svelte';

vi.mock('$app/stores', () => import('../test/app-context'));

const href = (name: string) => screen.getByRole('link', { name }).getAttribute('href');

describe.each([
	['the root', ErrorPage],
	['the app', AppErrorPage],
])('the page a failed sign-in check lands on, in %s', (_where, ErrorPage) => {
	beforeEach(() => resetAppContext());

	it('offers a sign-in that could not be confirmed another try, and a way out', () => {
		setPageError('/vault?tasks=24', 503, {
			message: 'Could not load your account',
			signIn: 'retry',
		});
		render(ErrorPage);
		expect(screen.getByRole('heading').textContent).toBe('Could not load your account');
		expect(href('Try again')).toBe('/vault?tasks=24');
		expect(screen.queryByRole('link', { name: 'Sign in again' })).toBeNull();
		const form = screen.getByRole('button', { name: 'Sign out' }).closest('form');
		expect(form?.getAttribute('action')).toBe('/auth/logout');
		expect(form?.getAttribute('method')?.toLowerCase()).toBe('post');
	});

	it('offers the sign-in itself, back to the same page, when that is what may help', () => {
		setPageError('/vault?tasks=24', 403, { message: 'Not accepted', signIn: 'sign-in' });
		render(ErrorPage);
		expect(href('Sign in again')).toBe('/auth/login?returnTo=%2Fvault%3Ftasks%3D24');
	});
});

describe('the page any other failed load lands on', () => {
	beforeEach(() => resetAppContext());

	it('says nothing about signing in for any other error', () => {
		setPageError('/nowhere', 404, { message: 'Not Found' });
		render(ErrorPage);
		expect(screen.queryByRole('button', { name: 'Sign out' })).toBeNull();
		expect(href('Go to the start page')).toBe('/');
	});
});
