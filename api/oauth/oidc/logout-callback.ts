/**
 * `GET /oauth/oidc/logout-callback` (Vercel entry point) — where an upstream OpenID Connect
 * provider sends the browser back after ending its session at sign-out. Thin wrapper — handler
 * logic and tests live in `packages/temper-cloud/src/oauth/end-session.ts`.
 *
 * Served only on instances running temper's own authorization server (`AS_ISSUER` set); it 404s
 * elsewhere.
 */

export async function GET(req: Request): Promise<Response> {
  // Dynamic import to avoid ESM/CJS conflict in Vercel's hybrid runtime — see api/oauth/token.ts.
  const { traceRequest } = await import("../../../packages/temper-cloud/src/tracing.js");
  return traceRequest(req, "/oauth/oidc/logout-callback", async () => {
    const { isTemperAsMode } = await import("../../../packages/temper-cloud/src/oauth/env.js");
    if (!isTemperAsMode()) {
      return new Response("Not Found", { status: 404 });
    }
    const { handleUpstreamLogoutReturn } = await import(
      "../../../packages/temper-cloud/src/oauth/end-session.js"
    );
    return handleUpstreamLogoutReturn(req);
  });
}
