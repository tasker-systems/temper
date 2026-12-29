import { error } from '@sveltejs/kit';
import { requireToken } from '$lib/server/account';
import { ApiError, apiGet } from '$lib/server/api';
import { bounded } from '$lib/server/bounded';
import type { ContextRow, ResourceListResponse } from '$lib/types';
import type { ShapeView } from '$lib/types/generated/data_artifact_shape';
import type { ReachVia } from '$lib/types/generated/reach';
import { doorParams } from '$lib/vault-filters';
import { PLACE_NOT_AVAILABLE, toVaultList } from '$lib/vault-list';
import type { PageServerLoad } from './$types';

const DEFAULT_LIMIT = 50;

export const load: PageServerLoad = async ({ locals, url, params: routeParams, parent }) => {
	const accessToken = requireToken(locals, url);
	// The whole query string rides through to the door, except `context_ref`, which this route
	// pins from its own path — the browser mounts with the Context select suppressed to match.
	// `doorParams`: an empty/whitespace-only filter param is dropped rather than forwarded, so
	// the door and `parseFilters` agree about what is narrowing the set.
	const params = doorParams(url.searchParams);
	params.set('context_ref', `${routeParams.owner}/${routeParams.context}`);
	if (!params.has('limit')) params.set('limit', String(DEFAULT_LIMIT));
	const resources = await apiGet<ResourceListResponse>(
		`/api/resources?${params}`,
		accessToken,
	).catch((err: unknown) => {
		if (err instanceof ApiError && (err.status === 404 || err.status === 403)) {
			throw error(404, PLACE_NOT_AVAILABLE);
		}
		throw err;
	});

	// Governance is context-scoped, and this route addresses the context by ref while the shapes
	// door addresses it by id. The layout's `/n` read already carries every visible context's row,
	// so resolution costs nothing — and when that read failed (`null`) or this context is not
	// among the visible rows, `null` is the honest answer: nobody resolved, so nothing is claimed.
	// The `[owner]` param matches the already-sigil'd `owner_ref` literally — that is how
	// `contextHref` builds these very URLs.
	const { contexts } = await parent();
	const context = contexts?.find(
		(c) => c.owner_ref === routeParams.owner && c.slug === routeParams.context,
	);
	const shapes = context
		? bounded(
				apiGet<ShapeView[]>(`/api/contexts/${context.id}/shapes`, accessToken),
				'governed families',
			)
		: null;

	// How the reader reaches this context, from its single-object read (the list carries no reach).
	// Only the route, never a team: the read names neither. A read that fails or is not asked
	// answers `null`, and `null` renders no marker — the marker claims nothing it was not told.
	const reach: Promise<ReachVia | null> | null = context
		? apiGet<ContextRow>(`/api/contexts/${context.id}`, accessToken).then(
				(c) => c.reach?.via ?? null,
				() => null,
			)
		: null;

	return {
		owner: routeParams.owner,
		context: routeParams.context,
		list: toVaultList(resources),
		shapes,
		reach,
	};
};
