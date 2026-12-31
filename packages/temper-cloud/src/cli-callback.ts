/**
 * CLI auth callback relay logic. The authorization server redirects here with
 * ?code=…&state={port}, or with ?error=…&state={port} when the sign-in failed;
 * we redirect the answer to the CLI's localhost server on that port. The redirect
 * target depends only on `state`, so this is host-neutral — the `host` argument
 * is used solely as a parse base when `rawUrl` is relative.
 */
import { isProviderFailure } from "./oauth/provider-errors.js";
import { failedWith } from "./tracing.js";

/** The most of an error that is relayed: it arrives in an address anyone can write. */
const MAX_ERROR_LENGTH = 128;
const MAX_DESCRIPTION_LENGTH = 512;

function plain(body: string, status: number): Response {
  return new Response(body, {
    status,
    headers: { "Content-Type": "text/plain" },
  });
}

/** The CLI's port, or `null` when `state` does not carry one. */
function cliPort(state: string | null): number | null {
  const port = Number.parseInt(state ?? "", 10);
  return Number.isNaN(port) || port < 1024 || port > 65535 ? null : port;
}

function toCli(port: number, query: string): Response {
  // Set the Location header manually rather than via `Response.redirect()`:
  // the latter runs the target through WHATWG URL normalization, which appends
  // a trailing slash (`localhost:PORT/?code=…`) the CLI's bare-port listener
  // does not expect. Keep the target byte-exact.
  return new Response(null, {
    status: 302,
    headers: { Location: `http://localhost:${port}?${query}` },
  });
}

export function buildCliCallbackResponse(rawUrl: string, host: string | null): Response {
  const base = `https://${host ?? "localhost"}`;
  const url = new URL(rawUrl, base);
  const state = url.searchParams.get("state");
  const port = cliPort(state);

  const error = url.searchParams.get("error")?.slice(0, MAX_ERROR_LENGTH);
  if (error) {
    const description = (url.searchParams.get("error_description") ?? "unknown error").slice(
      0,
      MAX_DESCRIPTION_LENGTH,
    );
    // Told, so that the CLI stops waiting. It shows the error in the browser and the terminal.
    return failedWith(
      isProviderFailure(error) ? "unverified_provider_failure" : "provider_refused",
      port === null
        ? plain(`Authentication failed: ${error} — ${description}`, 400)
        : toCli(port, new URLSearchParams({ error, error_description: description }).toString()),
    );
  }

  const code = url.searchParams.get("code");
  if (!code || !state) {
    return plain("Missing code or state parameter", 400);
  }
  if (port === null) {
    return plain("Invalid port in state parameter", 400);
  }
  return toCli(port, `code=${encodeURIComponent(code)}`);
}
