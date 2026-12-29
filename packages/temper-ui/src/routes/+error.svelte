<script lang="ts">
	import { page } from '$app/stores';

	// Where the reader was: loading it again is the retry, and signing in comes back to it.
	const here = $derived($page.url.pathname + $page.url.search);
	const signIn = $derived($page.error?.signIn);
</script>

<svelte:head>
	<title>{$page.status} · Temper</title>
</svelte:head>

<main class="mx-auto max-w-md px-6 py-16 text-tp-text">
	<p class="mb-2 text-sm text-tp-text-subtle">{$page.status}</p>
	<h1 class="mb-6 text-lg">{$page.error?.message ?? 'Something went wrong'}</h1>
	{#if signIn}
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
	{:else}
		<a class="text-sm underline" href="/">Go to the start page</a>
	{/if}
</main>
