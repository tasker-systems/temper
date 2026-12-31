/**
 * `GET`/`POST /oauth/logout` (Vercel entry point) — the AS-mode end-session endpoint.
 *
 * Served only on instances running temper's own authorization server (`AS_ISSUER` set): their
 * RFC 8414 document advertises this path as `end_session_endpoint`. Auth0-fronted instances
 * never advertise it, so the entry 404s there.
 */

async function dispatch(req: Request): Promise<Response> {
  // Dynamic import to avoid ESM/CJS conflict in Vercel's hybrid runtime — see api/oauth/token.ts.
  const { traceRequest } = await import("../../packages/temper-cloud/src/tracing.js");
  return traceRequest(req, "/oauth/logout", async () => {
    const { isTemperAsMode } = await import("../../packages/temper-cloud/src/oauth/env.js");
    if (!isTemperAsMode()) {
      return new Response("Not Found", { status: 404 });
    }
    const { handleEndSession } = await import("../../packages/temper-cloud/src/oauth/end-session.js");
    const { getDb } = await import("../../packages/temper-cloud/src/db.js");
    return handleEndSession(req, getDb());
  });
}

export async function GET(req: Request): Promise<Response> {
  return dispatch(req);
}

export async function POST(req: Request): Promise<Response> {
  return dispatch(req);
}
