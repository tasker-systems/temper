<script lang="ts">
	import { page } from '$app/stores';
	import SignInActions from '$lib/components/SignInActions.svelte';

	const signIn = $derived($page.error?.signIn);
</script>

<div class="flex flex-col items-center justify-center h-full gap-4 text-tp-text-subtle">
	<div class="text-6xl font-light text-tp-text-subtle">{$page.status}</div>
	<h2 class="text-lg font-medium text-tp-text">{$page.error?.message ?? 'Something went wrong'}</h2>
	{#if signIn}
		<SignInActions {signIn} />
	{:else}
		<a href="/vault/all" class="text-xs text-tp-accent hover:text-tp-text">&larr; Back to vault</a>
	{/if}
</div>
