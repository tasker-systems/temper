import {
  assertSlackSecretsDistinct,
  requireEndpointEnv,
  MINT_DOOR,
  requireEnv,
  signedHeaders,
} from "./link.js";
import type { SlackNames } from "./names.js";

/**
 * The act-as-the-human mint call: agent -> temper-api.
 *
 * Same signing scheme as the link-state call (`signedHeaders`, reused rather than
 * reimplemented), but keyed on a DIFFERENT secret and that is load-bearing, not tidiness.
 * `SLACK_LINK_SECRET` gates an endpoint that answers a question — "is this principal linked?".
 * `SLACK_MINT_SECRET` gates one that hands back a token carrying that human's ENTIRE temper
 * reach. Sharing a key would make compromise of the cheap capability yield the expensive one.
 * temper states the split at `crates/temper-services/src/config.rs:32-48` and enforces it with a
 * separate router + layer (`slack_mint_internal_routes`, `require_slack_mint_signature`).
 *
 * That transport gate is also the ONLY thing enforcing "naming a principal must not be
 * sufficient to mint its token" — the principal in the body is trusted precisely because only a
 * holder of the mint secret could have put it there. So this module must derive `principalId`
 * from eve's signature-verified `app_mention`, never from anything a Slack user can type.
 */

/**
 * `SlackMintRefusal` and `Refusal` are GENERATED from the Rust by ts-rs — not mirrored by hand.
 *
 * `cargo make generate-ts-types` writes `agent/generated/` from
 * `crates/temper-core/src/types/slack.rs` (`SlackMintRefusal`) and its transitive closure
 * (`Refusal`/`Standing`/`ActorAuthority` from temper-principal). The package gets its own copy
 * rather than importing temper-ui's because it is workspace-isolated by design (CLAUDE.md), and
 * `.github/scripts/check-ts-rs-drift.sh` fails the build if the committed files stop matching
 * what the Rust emits.
 *
 * **Do not edit those files, and do not re-mirror these types here.** A hand-written copy is
 * exactly what shipped a mention agent speaking a retired wire contract while `tsc` and 79 tests
 * stayed green (PR #498) — the drift was between languages, where no single-language gate can see
 * it.
 *
 * **The remedy splits on `reason`, and that split is the point of the type.** `not_vaulted` is
 * fixed by re-linking, and it is the one arm that carries the fix: `authorize_url`, a fresh
 * single-use link that temper issued because it had just decided the grant was missing or dead.
 * Every `standing` refusal is fixed by an ADMIN, and re-linking does nothing for it — telling a
 * denied human to reconnect sends them round a loop that cannot terminate. The former flat
 * `revoked` arm said exactly that to everyone. The type has no URL on that arm, so the agent has
 * none to offer there.
 */
export type { SlackMintRefusal } from "../generated/slack_link.js";
export type { Refusal } from "../generated/admission.js";

import type { SlackMintRefusal } from "../generated/slack_link.js";

/**
 * What temper says when asked to mint for this Slack principal — mirrors the Rust
 * `SlackMintResponse` (`#[serde(tag = "status", rename_all = "snake_case")]`,
 * `crates/temper-api/src/handlers/slack_mint.rs:33-47`), which itself mirrors `MintOutcome`.
 *
 * A discriminated union because neither arm is an error, so neither is an HTTP failure: a 200
 * carrying a refusal is the honest encoding of *"the request was fine; there is nothing to mint,
 * and here is exactly why."* Collapsing it into a nullable token would force the agent to say
 * one vague thing about every refusal.
 *
 * **Two arms outside, three tags nested.** `status` discriminates token-vs-refused, `reason`
 * discriminates the refusal, and `kind` discriminates the standing beneath it:
 * `{"status":"refused","reason":"standing","refusal":{"kind":"denied"}}`. The Rust side notes
 * these three tags are distinct precisely so they nest without collision — a newtype
 * `Standing(Refusal)` under a shared tag emitted a duplicate `kind` key and would arrive here as
 * an uninhabitable type.
 */
export type MintOutcome =
  | {
      readonly status: "token";
      readonly access_token: string;
      /**
       * Absolute expiry, epoch **MILLISECONDS** — `Date.now()`-comparable, which is the unit
       * eve's `TokenResult.expiresAt` expects. The server converts
       * (`slack_mint.rs`, `expires_at.timestamp_millis()`) so this side does no arithmetic:
       * a seconds value would deserialize just as well and merely claim the token expired
       * in 1970, and the resulting "always expired" cache would look like a server bug.
       */
      readonly expires_at_ms: number;
    }
  | ({ readonly status: "refused" } & SlackMintRefusal);

/**
 * Runtime check that a parsed mint body really is one of the two arms the Rust
 * `SlackMintResponse` can serialize (`#[serde(tag = "status", rename_all = "snake_case")]`,
 * `crates/temper-api/src/handlers/slack_mint.rs:33-47`): a `token` arm carrying the credential and
 * its millisecond expiry, or a `refused` arm carrying one of the three `SlackMintRefusal` reasons,
 * `not_vaulted` with its re-link URL. The same fetch-layer check `requestLinkState` applies to its
 * response. Extra fields are tolerated,
 * matching serde's own default — the union arms, not the full key set, are the contract. The
 * `standing` payload is checked only for object-ness: `Refusal`'s kinds are the server's
 * vocabulary to extend, and `unrecognized_standing` is itself a kind a newer server may send.
 */
function isMintOutcome(value: unknown): value is MintOutcome {
  if (typeof value !== "object" || value === null) return false;
  const arm = value as {
    status?: unknown;
    access_token?: unknown;
    expires_at_ms?: unknown;
    reason?: unknown;
    refusal?: unknown;
    authorize_url?: unknown;
  };
  if (arm.status === "token") {
    return typeof arm.access_token === "string" && typeof arm.expires_at_ms === "number";
  }
  if (arm.status === "refused") {
    if (arm.reason === "not_linked") return true;
    // A `not_vaulted` without its URL is a server older than this agent. Refusing it lands the user
    // on the generic retry line, which is wrong but recoverable once temper-api is deployed; inventing
    // a URL-less arm would mean a reply with no remedy in it.
    if (arm.reason === "not_vaulted") {
      return typeof arm.authorize_url === "string" && arm.authorize_url.length > 0;
    }
    return arm.reason === "standing" && typeof arm.refusal === "object" && arm.refusal !== null;
  }
  return false;
}

/**
 * Ask temper for an access token to act as the human who mentioned us.
 *
 * `principalId` is passed WHOLE. It has 2-4 segments and must never be split. `names` are for the
 * confirmation page behind a `not_vaulted` refusal's `authorize_url`; a caller that discards that
 * URL has no reason to pass them.
 */
export async function requestMintedToken(
  principalId: string,
  names: SlackNames = {},
): Promise<MintOutcome> {
  // The route this guards is the expensive one, so it re-asserts rather than trusting that
  // `requestLinkState` ran first: `getToken` (`lib/mcp-auth.ts`) mints without going through
  // link-state at all, so the mint path is genuinely reachable without the earlier check.
  assertSlackSecretsDistinct();

  const baseUrl = requireEndpointEnv("TEMPER_API_URL");
  const secret = requireEnv("SLACK_MINT_SECRET");

  const body = JSON.stringify({ slack_principal_id: principalId, ...names });
  const res = await fetch(`${baseUrl.replace(/\/$/, "")}${MINT_DOOR}`, {
    method: "POST",
    // Never follow a redirect. fetch strips `Authorization` on a cross-origin hop but resends
    // these signature headers and the body, and the signature does not cover the host — so a 307 to
    // `http://…` would undo `requireEndpointEnv` and return the response in the clear.
    redirect: "error",
    headers: {
      "content-type": "application/json",
      ...signedHeaders(secret, MINT_DOOR, Date.now() / 1000, body),
    },
    body,
  });

  if (!res.ok) {
    throw new Error(`mint failed: ${res.status}`);
  }

  const outcome: unknown = await res.json();
  if (!isMintOutcome(outcome)) {
    // The same failure class as the non-2xx throw above — the response is not an answer this
    // path can act on — so it propagates the same way: the channel's catch turns it into the
    // generic retry ephemeral instead of a turn that mints or refuses on an invented shape.
    // Names the discriminants and whether a URL was present — never the body, which may carry
    // the token or the re-link URL. `not_vaulted` with no URL is the expected shape of an
    // agent deployed ahead of temper-api, so it is called out by name.
    const o = outcome as { status?: unknown; reason?: unknown; authorize_url?: unknown } | null;
    const str = (v: unknown) => (typeof v === "string" ? v : "none");
    const skew =
      o?.status === "refused" && o?.reason === "not_vaulted"
        ? " — not_vaulted without authorize_url: is temper-api older than this agent?"
        : "";
    throw new Error(
      `mint returned an unrecognized response (status: ${str(o?.status)}, reason: ${str(
        o?.reason,
      )}, authorize_url: ${typeof o?.authorize_url})${skew}`,
    );
  }
  return outcome;
}
