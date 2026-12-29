<script lang="ts">
	import type { PageData } from './$types';

	let { data }: { data: PageData } = $props();
</script>

<svelte:head>
	<title>{data.title} · Temper</title>
</svelte:head>

<main class="mx-auto max-w-md px-6 py-16 text-tp-text">
	<h1 class="mb-4 text-lg">{data.title}</h1>
	{#if data.signedIn}
		<p class="mb-6 text-sm text-tp-text-muted">
			You are already signed in to Temper in this browser, so there is nothing more to do.
		</p>
		<a class="underline" href={data.returnTo} data-sveltekit-reload>Continue to Temper</a>
	{:else}
		<p class="mb-6 text-sm text-tp-text-muted">{data.detail}</p>
		<a class="underline" href={data.signInHref} data-sveltekit-reload>Sign in again</a>
	{/if}
</main>
