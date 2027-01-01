/**
 * Browser-facing reverse proxy for the API/MCP/OAuth surface.
 *
 * The canonical deployment serves `/api`, `/mcp`, `/oauth`, and `/.well-known`
 * on the UI origin (so MCP clients can connect to `https://temperkb.io/mcp` and
 * OAuth discovery resolves at the apex domain). That used to be a static
 * `rewrites` block in `vercel.json` pointing at a hardcoded canonical host —
 * which a self-hosted install deployed from the monorepo cannot override,
 * because `vercel.json` rewrites don't interpolate env and the file is shared
 * across every UI target.
 *
 * Instead, `hooks.server.ts` forwards these prefixes to an operator-configurable
 * upstream (`API_BASE_URL`, read at runtime from `$env/dynamic/private`). The
 * UI's own server-side data loaders already use `API_BASE_URL` (api+mcp are
 * co-deployed on one host), so a single env var configures both. This keeps the
 * UI single-origin (request headers pass through, minus the browser's cookies
 * other than a sign-in's own: see `signInCookies`)
 * and fully env-driven.
 *
 * `isProxiedPath` / `buildUpstreamUrl` are pure and unit-tested; `proxyRequest`
 * owns the env read and the fetch.
 */

import { randomBytes } from 'node:crypto';
import { error, type RequestEvent } from '@sveltejs/kit';
import { activeTraceparent } from '@tasker-systems/temper-telemetry-ts';
import { env } from '$env/dynamic/private';
import { EDGE_PROXY_HEADER, edgeProxySecret } from './edge-proxy';

/** Path roots forwarded to the upstream API/MCP host. */
const PROXIED_ROOTS = ['/mcp', '/oauth', '/.well-known', '/api'];

/**
 * Which proxied root a path belongs to (`/mcp`, `/oauth`, `/.well-known`, `/api`),
 * or null when the path is not proxied. Matches each root exactly or as a path
 * prefix (`/mcp` and `/mcp/...`), but not paths that merely share a leading
 * substring (`/mcpfoo`).
 */
export function proxiedRoot(pathname: string): string | null {
	return PROXIED_ROOTS.find((root) => pathname === root || pathname.startsWith(`${root}/`)) ?? null;
}

/** Whether an inbound request path should be reverse-proxied to the upstream. */
export function isProxiedPath(pathname: string): boolean {
	return proxiedRoot(pathname) !== null;
}

/** Where the upstream identity provider returns the browser; the one upstream route that reads a cookie. */
const OIDC_CALLBACK_PATH = '/oauth/oidc/callback';

/**
 * The names of the cookies the authorization server ties a sign-in to its browser with, set at
 * `/oauth/oidc/login` (temper-cloud's `oidc/browser-binding.ts`). `__Host-` is absent only on an
 * `http` loopback deployment.
 */
const SIGN_IN_COOKIE = /^(__Host-)?temper_oidc_[A-Za-z0-9_-]+$/;

/**
 * The `cookie` header to forward, or null for none. The browser's cookies for this origin include
 * the UI's own encrypted session and PKCE cookies, which are the UI's alone, so only the sign-in
 * cookies are kept, and only for the callback that reads them.
 */
export function signInCookies(pathname: string, cookie: string | null): string | null {
	if (pathname !== OIDC_CALLBACK_PATH || !cookie) {
		return null;
	}
	const kept = cookie
		.split(';')
		.map((pair) => pair.trim())
		.filter((pair) => SIGN_IN_COOKIE.test(pair.split('=', 1)[0]));
	return kept.length > 0 ? kept.join('; ') : null;
}

/** Join the upstream base (trailing slash tolerated) with the request path + query. */
export function buildUpstreamUrl(upstreamBase: string, pathname: string, search: string): string {
	return `${upstreamBase.replace(/\/$/, '')}${pathname}${search}`;
}

/**
 * True when the upstream base resolves to the same host as the inbound request —
 * i.e. `API_BASE_URL` points at the UI's own origin. Forwarding to it would proxy
 * to ourselves forever (a platform 508 loop). This is a configuration mistake
 * that's easy to make when the UI and API share a public domain (the UI proxies
 * `/api` to the API): `API_BASE_URL` must be the API backend's *own* origin, not
 * the shared public origin. A malformed base is a different failure handled at
 * the `fetch` layer, so we don't flag it here.
 */
export function isSelfReferentialUpstream(upstreamBase: string, requestHost: string): boolean {
	try {
		return new URL(upstreamBase).host === requestHost;
	} catch {
		return false;
	}
}

/**
 * Time budget for the upstream to *begin* responding (send headers). The body
 * that follows is deliberately NOT bounded by this — an MCP streamed response
 * can hold the connection open well past it, and cutting the stream would be a
 * worse failure than the slow start we are guarding against. See `forwardOnce`.
 *
 * It sits above the API's own limit (`maxDuration: 60` in the root `vercel.json`) and below
 * temper-client's (`HTTP_REQUEST_TIMEOUT_SECS`, 75 s). A relay that gives up before the API does
 * reports a failure for a request that is still running, and for a write the caller cannot tell
 * whether it landed. The UI's own function must be allowed to run longer than this; Vercel's
 * default is 300 s with Fluid compute.
 */
export const UPSTREAM_CONNECT_TIMEOUT_MS = 65_000;

/**
 * Methods safe to replay after a connection-level failure. A `TypeError: fetch
 * failed` (undici, no HTTP status) can mean the request never reached the
 * upstream OR that a response was lost in flight, and the proxy cannot tell
 * which. Replaying a write could double-apply it — this proxy carries
 * `PATCH /api/resources` and `POST /api/auditor/.../complete`, both
 * non-idempotent — so only idempotent, effectively-bodyless methods are
 * retried by default; a write is retried only when it carries an idempotency
 * key (see {@link IDEMPOTENCY_KEY_HEADER}). Everything else surfaces as 502.
 */
const RETRYABLE_METHODS = new Set(['GET', 'HEAD']);

/**
 * Header a keyed write carries so the proxy can recognise it as retry-safe
 * WITHOUT parsing the body (issue #581, spike rung 3-C). It mirrors the request
 * body's `idempotency_key`; the temper-client sets both (see that crate's
 * `IDEMPOTENCY_KEY_HEADER`). The API dedups a keyed create on `(owner, key)`, so
 * a replay converges on the already-committed resource instead of minting a
 * duplicate — which is exactly what makes a keyed `POST` as replay-safe as a GET.
 * Compared case-insensitively via `Headers.has`.
 */
const IDEMPOTENCY_KEY_HEADER = 'idempotency-key';

/**
 * Whether a failed forward may be replayed: a safe method, or a write carrying a
 * client-minted idempotency key. An unkeyed write is never replayed — a dropped
 * connection there is genuinely ambiguous and a retry could double-apply.
 */
function isReplayable(request: Request): boolean {
	return (
		RETRYABLE_METHODS.has(request.method.toUpperCase()) ||
		request.headers.has(IDEMPOTENCY_KEY_HEADER)
	);
}

/** Options for {@link forwardRequest}; defaulted in production, overridden in tests. */
export interface ForwardOptions {
	/** Header/connect timeout in ms, for all attempts together. Default {@link UPSTREAM_CONNECT_TIMEOUT_MS}. */
	connectTimeoutMs?: number;
	/**
	 * Retries beyond the first attempt after a dropped connection, applied only where
	 * {@link isReplayable} allows. A timeout is never retried. Default 1.
	 */
	maxRetries?: number;
	/** The value to send as {@link EDGE_PROXY_HEADER}; absent sends no such header. */
	edgeProxySecret?: string;
}

/** True for the undici timeout we raise via `AbortController`, so it can map to 504 not 502. */
function isTimeout(err: unknown): boolean {
	return (
		typeof err === 'object' && err !== null && (err as { name?: string }).name === 'AbortError'
	);
}

const TRACEPARENT = 'traceparent';

/**
 * The W3C `traceparent` to forward, generating one when the caller sent none.
 *
 * This makes the proxy a *participant* in cross-service correlation rather than
 * a blind relay: the id it forwards is the same one the upstream (temper-api)
 * extracts into its root span, and the same one this proxy logs when a request
 * goes wrong — so a single id lines up the UI's logs, the API's logs, and (once
 * exported) a trace backend. It is the join key the 2026-08-01 triage had to
 * reconstruct by hand from timestamps across three projects.
 *
 * An inbound `traceparent` is forwarded unchanged (an authenticated caller such
 * as the steward owns a real span at that id). When absent, we mint a fresh
 * version-00, sampled id.
 *
 * This is now the **fallback** path. When span export is enabled (an OTLP endpoint
 * is configured), `forwardRequest` prefers `activeTraceparent()` — the id of the UI
 * server span opened in `hooks.server.ts`, which is a child of any inbound parent and
 * is actually exported — so the Rust side's post-auth span *link* resolves to a real
 * span instead of dangling. `resolveTraceparent` still runs when export is disabled
 * (local dev, endpoint-less installs), where the id is a correlation handle for logs
 * rather than a navigable span reference. Closes the "internal dangle" (task `019fbf24`).
 */
function resolveTraceparent(request: Request): string {
	const inbound = request.headers.get(TRACEPARENT);
	if (inbound) {
		return inbound;
	}
	// 16-byte trace-id + 8-byte span-id, lowercase hex; `-01` = sampled.
	return `00-${randomBytes(16).toString('hex')}-${randomBytes(8).toString('hex')}-01`;
}

/**
 * A single forward attempt: relay method/headers/body to `target` and hand back
 * the upstream response.
 *
 * Two details the platform-level rewrite used to handle for us, now ours:
 *   - `redirect: 'manual'` so an upstream 3xx is relayed to the browser rather
 *     than followed server-side (OAuth/MCP flows depend on the browser seeing
 *     the redirect).
 *   - `fetch` (undici) transparently decompresses the body but leaves the
 *     upstream's `content-encoding`/`content-length` in place; those now
 *     mis-describe the decoded bytes, so we strip them before relaying or the
 *     browser fails to decode the response.
 *
 * `new Request(target, request)` copies the method/headers/body stream and lets
 * fetch manage the `Host` header for the new target URL.
 *
 * The connect timeout is armed before the fetch and cleared the instant headers
 * arrive, so it bounds time-to-first-byte only and leaves the response body
 * stream to run for as long as it needs.
 */
async function forwardOnce(
	target: string,
	request: Request,
	traceparent: string,
	timeoutMs: number,
	bufferedBody?: ArrayBuffer,
	marker?: string,
	cookie?: string | null,
): Promise<Response> {
	// A request body is a single-use stream: `new Request(target, request)` consumes it, so a second
	// attempt would send nothing. When the caller buffered the body for replay (a keyed write), build
	// the outbound request from that buffer instead, so every attempt sends identical bytes. GET/HEAD
	// have no body and take the plain clone path.
	const outbound =
		bufferedBody !== undefined
			? new Request(target, {
					method: request.method,
					headers: request.headers,
					body: bufferedBody,
					redirect: 'manual',
				})
			: new Request(target, request);
	// Set (not append) so a forwarded inbound value is not duplicated, and a
	// generated one is present exactly once.
	outbound.headers.set(TRACEPARENT, traceparent);
	// Deleted unconditionally: a caller's own copy must never reach the upstream, whether or not
	// this deployment configures the secret.
	outbound.headers.delete(EDGE_PROXY_HEADER);
	if (marker) {
		outbound.headers.set(EDGE_PROXY_HEADER, marker);
	}
	outbound.headers.delete('cookie');
	if (cookie) {
		outbound.headers.set('cookie', cookie);
	}
	// Armed only once the outbound request is fully built, so nothing above can leave it running.
	const controller = new AbortController();
	const timer = setTimeout(() => controller.abort(), timeoutMs);
	let upstream: Response;
	try {
		upstream = await fetch(outbound, {
			redirect: 'manual',
			signal: controller.signal,
		});
	} finally {
		clearTimeout(timer);
	}
	const headers = new Headers(upstream.headers);
	headers.delete('content-encoding');
	headers.delete('content-length');
	return new Response(upstream.body, {
		status: upstream.status,
		statusText: upstream.statusText,
		headers,
	});
}

/**
 * Forward a request to `upstreamBase`, preserving method, headers (incl.
 * authorization, but of `cookie` only what `signInCookies` keeps), body, and query,
 * and relaying the upstream response.
 *
 * When the upstream cannot be reached, this returns a **502** (connection
 * failure) or **504** (connect timeout) rather than letting the `fetch`
 * rejection bubble into SvelteKit's generic `500 {"message":"Internal Error"}`.
 * The distinction is not cosmetic: temper-ui is a reverse proxy, so an upstream
 * blip is a *gateway* failure, not an application bug. Collapsing it into a 500
 * is what made a burst of transient proxy failures fire an error-anomaly alert
 * that looked like the UI had crashed (see the 2026-08-01 incident, where the
 * upstream API logged zero errors across the same window).
 */
export async function forwardRequest(
	upstreamBase: string,
	pathname: string,
	search: string,
	request: Request,
	options: ForwardOptions = {},
): Promise<Response> {
	const target = buildUpstreamUrl(upstreamBase, pathname, search);
	const timeoutMs = options.connectTimeoutMs ?? UPSTREAM_CONNECT_TIMEOUT_MS;
	// Prefer the active UI span's id (exported, so a receiver's link resolves) over a
	// forwarded/minted one; fall back to `resolveTraceparent` when export is disabled.
	const traceparent = activeTraceparent() ?? resolveTraceparent(request);
	const retries = isReplayable(request) ? (options.maxRetries ?? 1) : 0;

	// Buffer a retryable write's body once, up front, so each attempt replays identical bytes (see
	// `forwardOnce`). Only for a keyed write with a body and retries enabled — GET/HEAD have no body,
	// and an unkeyed write never retries, so both skip the read and stream straight through.
	const bufferedBody = retries > 0 && request.body ? await request.arrayBuffer() : undefined;

	// One budget for all attempts, so a retry after a late drop cannot outlast the caller.
	const deadline = Date.now() + timeoutMs;
	let lastErr: unknown;
	let attempts = 0;
	while (attempts <= retries) {
		attempts += 1;
		try {
			const response = await forwardOnce(
				target,
				request,
				traceparent,
				deadline - Date.now(),
				bufferedBody,
				options.edgeProxySecret,
				signInCookies(pathname, request.headers.get('cookie')),
			);
			// An upstream that answered with a server error is a different failure
			// from an unreachable one — it is relayed as-is (not rewritten), but the
			// join key is logged so it can be lined up against the upstream's own
			// logs. `x-vercel-id` is the upstream invocation's id; `traceparent` is
			// the cross-service one. Healthy responses stay unlogged — this is the
			// per-request hot path.
			//
			// The log names the PATH, never the full URL: the query string is
			// attacker/chosen caller input (OAuth codes, tokens, search terms have
			// all ridden there) and does not belong in the log stream.
			if (response.status >= 500) {
				console.error('proxy: upstream server error', {
					pathname,
					method: request.method,
					status: response.status,
					traceparent,
					upstreamId: response.headers.get('x-vercel-id') ?? undefined,
				});
			}
			return response;
		} catch (err) {
			lastErr = err;
			// The budget is spent, and the upstream may still be working on this attempt: a second one
			// would run beside it.
			if (isTimeout(err)) {
				break;
			}
		}
	}

	// Every attempt failed at the connection layer. Relay as a gateway error and
	// log the `traceparent` (forwarded or generated by `resolveTraceparent`),
	// target, and method so the blip can be lined up against the upstream's own
	// logs. There is no upstream response to read an `x-vercel-id` from here,
	// precisely because the fetch never completed.
	const timedOut = isTimeout(lastErr);
	// Same rule as the 5xx arm above: the path joins the logs, the query string
	// never leaves the request.
	console.error('proxy: upstream unreachable', {
		pathname,
		method: request.method,
		traceparent,
		attempts,
		timedOut,
		error: lastErr instanceof Error ? lastErr.message : String(lastErr),
	});
	return new Response(
		JSON.stringify({
			message: timedOut
				? 'Gateway Timeout: upstream API did not respond in time'
				: 'Bad Gateway: upstream API unreachable',
		}),
		{ status: timedOut ? 504 : 502, headers: { 'content-type': 'application/json' } },
	);
}

/** Forward the inbound SvelteKit request to the operator-configured upstream. */
export async function proxyRequest(event: RequestEvent): Promise<Response> {
	const upstream = env.API_BASE_URL;
	if (!upstream) {
		throw error(500, 'Proxy upstream not configured: set API_BASE_URL');
	}
	if (isSelfReferentialUpstream(upstream, event.url.host)) {
		// Static client-facing message. The operator hint — which names the
		// configured upstream origin — goes to the log, not into the thrown error:
		// `traceRequest` records thrown errors as OTel exceptions, so an embedded
		// origin would export to the span backend.
		console.error(
			`proxy: API_BASE_URL=${upstream} resolves to this same origin (${event.url.host}); ` +
				`set API_BASE_URL to the API backend's own origin, not the UI origin.`,
		);
		throw error(500, 'Proxy upstream is misconfigured.');
	}
	return forwardRequest(upstream, event.url.pathname, event.url.search, event.request, {
		edgeProxySecret: edgeProxySecret(),
	});
}
