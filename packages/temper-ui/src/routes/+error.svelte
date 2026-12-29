<script lang="ts">
	import { page } from '$app/stores';
	import SignInActions from '$lib/components/SignInActions.svelte';

	const signIn = $derived($page.error?.signIn);
</script>

<svelte:head>
	<title>{$page.status} · Temper</title>
</svelte:head>

<main class="mx-auto max-w-md px-6 py-16 text-tp-text">
	<p class="mb-2 text-sm text-tp-text-subtle">{$page.status}</p>
	<h1 class="mb-6 text-lg">{$page.error?.message ?? 'Something went wrong'}</h1>
	{#if signIn}
		<SignInActions {signIn} />
	{:else}
		<a class="text-sm underline" href="/">Go to the start page</a>
	{/if}
</main>
