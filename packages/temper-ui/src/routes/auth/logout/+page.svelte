<script lang="ts">
	import type { ActionData } from './$types';

	let { form }: { form: ActionData } = $props();
</script>

<svelte:head>
	<title>Sign out · Temper</title>
	{#if form?.continueTo}
		<meta http-equiv="refresh" content={`0;url=${form.continueTo}`} />
	{/if}
</svelte:head>

<main class="mx-auto max-w-sm px-6 py-16 text-tp-text">
	{#if form?.continueTo}
		<p data-testid="signing-out">
			Signing out… <a class="underline" href={form.continueTo}>Continue</a>
		</p>
	{:else}
		<h1 class="mb-4 text-lg">Sign out of Temper?</h1>
		<form method="POST">
			<button
				type="submit"
				class="rounded border border-tp-rule-strong px-3 py-1.5 text-sm text-tp-text-muted hover:text-tp-text"
			>
				Sign out
			</button>
		</form>
	{/if}
</main>
