<script lang="ts">
	import { page } from '$app/stores';

	/**
	 * What a reader can do about a sign-in that could not be confirmed (`App.Error.signIn`). Every
	 * link loads the page afresh, so the whole of it is asked for again.
	 */
	let { signIn }: { signIn: NonNullable<App.Error['signIn']> } = $props();

	// Where the reader was: loading it again is the retry, and signing in comes back to it.
	const here = $derived($page.url.pathname + $page.url.search);
</script>

<ul class="flex flex-wrap items-center gap-6 text-sm">
	<li><a class="underline" href={here} data-sveltekit-reload>Try again</a></li>
	{#if signIn === 'sign-in'}
		<li>
			<a
				class="underline"
				href={`/auth/login?returnTo=${encodeURIComponent(here)}`}
				data-sveltekit-reload>Sign in again</a
			>
		</li>
	{/if}
	<li>
		<form method="POST" action="/auth/logout">
			<button type="submit" class="underline">Sign out</button>
		</form>
	</li>
</ul>
