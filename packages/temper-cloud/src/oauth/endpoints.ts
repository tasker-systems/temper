// Wires the OAuth-authorize -> SAML round-trip -> authorization-code endpoints. This is thin HTTP
// glue over already-tested building blocks (src/oauth/flow.ts, src/saml/*.ts, src/oauth/mint.ts) --
// no persistence or SAML logic lives here.
import type { NeonClient } from "../db.js";
import { logger } from "../logger.js";
import { loadActiveConnector } from "../oidc/connector.js";
import { loadActiveIdp, type SamlIdpRow } from "../saml/config.js";
import { guardReplay, ReplayError } from "../saml/replay.js";
import {
  buildLoginRedirect,
  buildSpMetadata,
  extractGroups,
  groupProvisioningConfigured,
  mapProfileToClaims,
  signingKeysUsable,
  validateAssertion,
} from "../saml/sp.js";
import {
  type FailureCode,
  failedWith,
  failingWith,
  isStoreError,
  noteClient,
  noteGrantType,
} from "../tracing.js";
import { isRedirectUriAllowed, loadClientRegistry } from "./clients.js";
import { issuerUrl, optionalEnv, requireEnv, servedAudiences } from "./env.js";
import {
  bindCodeToFlow,
  CODE_TTL_SECONDS,
  consumeCode,
  createPendingFlow,
  endRefreshChain,
  findRotatedToken,
  NoPendingFlow,
  PENDING_FLOW_TTL_SECONDS,
  recordRefreshReplay,
  rotateRefreshToken,
  storeRefreshToken,
  unmarkRotation,
} from "./flow.js";
import { type ClientLifetimeMap, loadClientLifetimes, MAX_LIFETIME_SECONDS } from "./lifetimes.js";
import { touchMachineLastSeen, verifyMachineSecret } from "./machine-clients.js";
import {
  accessTtlSeconds,
  type MintedClaims,
  mintAccessToken,
  mintMachineAccessToken,
  newOpaqueToken,
  type RefreshedClaims,
} from "./mint.js";
import { reconcileMemberships } from "./reconcile.js";
import {
  RECONCILE_CHANNEL,
  RESOLVE_CHANNEL,
  recordChannelFailure,
  recordChannelSuccess,
} from "./reconcile-health.js";
import { connectClassEnabled, dcrClientGrants, verifyDcrClientSecret } from "./register.js";
import { resolvePrincipal } from "./resolve.js";

/**
 * How long a consumed SAML assertion ID is retained in the replay guard — stamped as the row's
 * `expires_at` at the `guardReplay` call site below.
 *
 * **The floor this buys is only safe while it covers the assertion window above it.** An assertion
 * stays presentable until its IdP-issued `NotOnOrAfter` widened by the pinned clock skew and capped
 * early by `SAML_MAX_ASSERTION_AGE_MS` when non-zero (`../saml/config.ts`) — of the two pinned
 * windows, only skew can extend presentability; maxAge can only shorten it — so retention must
 * cover that window or a captured assertion replays after the guard has forgotten it. The
 * coupling is asserted, not assumed — `tests/saml/config.test.ts` binds the numbers on both sides.
 * The window half beyond this constant is the reaper's to cover: `as_reap_service` in
 * temper-services subtracts the operator-stated `AS_SAML_ASSERTION_MAX_SECONDS` and never deletes
 * a row before it, and this constant is the margin absorbing host/DB clock disagreement in that
 * arithmetic — shrink it with care.
 */
export const REPLAY_TTL_SECONDS = 600;
/** Default TTL for a freshly-issued refresh token, when AS_REFRESH_TTL_SECONDS is unset/invalid. */
const DEFAULT_REFRESH_TTL_SECONDS = 2592000;
/**
 * Default absolute lifetime of a refresh CHAIN, when AS_REFRESH_CHAIN_MAX_SECONDS is unset/invalid.
 * 90 days — a meaningful multiple of the 30-day per-token TTL, so rotation still does its job,
 * and a bound an operator can state at an offboarding review. Mirrored as a literal in the
 * migration's backfill (20260825000010), which cannot read this env.
 */
const DEFAULT_REFRESH_CHAIN_MAX_SECONDS = 7776000;
/**
 * Ceiling on a configured chain lifetime — ten years. Not a policy, a units check: anything above
 * this is a seconds-vs-milliseconds slip rather than an intent, and a chain that outlives the
 * deployment is not a bound. The same ceiling holds every per-client lifetime.
 */
const MAX_REFRESH_CHAIN_SECONDS = MAX_LIFETIME_SECONDS;
/**
 * Default grace window for a replayed refresh token, when AS_REFRESH_REPLAY_GRACE_SECONDS is unset
 * or unusable. Ten seconds.
 *
 * **This is the boundary between a client and a thief, so it is stated rather than implied.** A
 * rotated token that comes back is, per RFC 6819 §5.2.2.3, the canonical indication that a chain
 * has been copied — but it is also what an ordinary client produces in two benign ways. It may
 * have lost the response carrying the successor and retried; or it may have had two requests in
 * flight at once, one of which lost the race. Both arrive within seconds of the rotation, because
 * both are the same HTTP exchange still happening. A replay hours or days later has neither
 * explanation available to it.
 *
 * **Ten and not sixty, because the two benign cases cost differently to get wrong, and only one of
 * them is what this window is for.** A client that lost the response holds no live token and must
 * re-authenticate whatever we do — ending its chain costs it nothing, and mislabelling its retry
 * costs an operator one row to read past. The concurrent-refresh client is the one that actually
 * holds the successor, and its two requests are one exchange still in flight: that resolves in well
 * under a second, not in a minute.
 *
 * The width has a cost running the other way, which is why it is not generous. The AS only ever
 * sees the LOSER of a rotation race and cannot tell whether the winner was the client or someone
 * holding a copy. Inside the window it lets the winner keep the session and files the presentation
 * as benign — so every second of width is a second in which a fresh theft is answered gently and
 * recorded as a retry. Ten covers the case this exists for and leaves six times less of that.
 *
 * Zero is a legal setting and means the BCP's strictest reading: every replay ends the chain.
 */
export const DEFAULT_REFRESH_REPLAY_GRACE_SECONDS = 10;
/** Ceiling on a configured replay grace window — one hour. A units check, not a policy. */
const MAX_REPLAY_GRACE_SECONDS = 3600;
/**
 * `Retry-After` on a refresh whose rotation the token store did not answer. When the guard
 * committed before its reply was lost, a retry inside the grace window is filed as a client retry
 * and one outside it as a hostile replay. The window is measured from the start of the rotation, not
 * from this response, so this and the longest a statement may take (`DB_CALL_LIMIT_MS` in `../db.ts`)
 * together stay under the default window. A client honouring this lands inside it when the rotation
 * committed before the client came back. It can land outside when:
 *
 * - the rotation is still running then. The retry waits for it and is judged once it commits.
 * - the rotation was answered, and the statements after it (storing the successor, then withdrawing
 *   the mark) did not. Their limits add up, and that answer carries no `Retry-After`.
 * - the client comes back later than asked. None of temper's own clients reads this header here.
 *
 * In each of these the session is lost inside the window and outside it. Only the record differs.
 */
export const ROTATION_RETRY_AFTER_SECONDS = 2;

/** Validated refresh-token TTL, read from AS_REFRESH_TTL_SECONDS (mirrors mint.ts's accessTtlSeconds). */
function refreshTtlSeconds(): number {
  const raw = optionalEnv("AS_REFRESH_TTL_SECONDS");
  if (!raw) {
    return DEFAULT_REFRESH_TTL_SECONDS;
  }
  const parsed = Number(raw);
  return Number.isFinite(parsed) && parsed > 0 ? parsed : DEFAULT_REFRESH_TTL_SECONDS;
}

/**
 * Validated chain lifetime, read from AS_REFRESH_CHAIN_MAX_SECONDS.
 *
 * The bound an operator states: how long a session can live at most, measured from the last full
 * SAML login. Rotation cannot move it; only another login can. It is also the arm that holds
 * independently of standing — reconciliation against the IdP acts on `source='idp'` team
 * memberships and leaves standing `approved`, so a clock covers that axis where an admission check
 * does not.
 */
function refreshChainMaxSeconds(): number {
  const raw = optionalEnv("AS_REFRESH_CHAIN_MAX_SECONDS");
  if (!raw) {
    return DEFAULT_REFRESH_CHAIN_MAX_SECONDS;
  }
  const parsed = Number(raw);
  if (!Number.isFinite(parsed) || parsed <= 0 || parsed > MAX_REFRESH_CHAIN_SECONDS) {
    // REFUSE rather than substitute, which is where this parser parts company with its two
    // siblings above. Those describe how often a token is reminted; this one is the number the
    // playbook tells an operator to state at an offboarding review. Silently swallowing
    // `AS_REFRESH_CHAIN_MAX_SECONDS=7d` and serving 90 days would make what they deployed and what
    // they reported differ by an order of magnitude, with nothing anywhere disagreeing.
    //
    // The upper bound catches the same mistake in the other direction: a value in milliseconds is
    // finite, positive, and yields a deadline centuries out — an unbounded chain wearing a bound's
    // clothes. Past ~1e13 it also overflows `new Date(...)`, which would surface as a 500 on every
    // login rather than as anything a reader could diagnose.
    throw new Error(
      `AS_REFRESH_CHAIN_MAX_SECONDS must be a positive number of seconds no greater than ` +
        `${MAX_REFRESH_CHAIN_SECONDS}; got ${JSON.stringify(raw)}`,
    );
  }
  return parsed;
}

/** The per-token lifetimes a pair minted for one client carries. */
interface PairLifetimes {
  accessTtlSeconds: number;
  refreshTtlSeconds: number;
}

/** `clientId`'s `AS_CLIENT_LIFETIMES` entry, or none. Own keys only: a client id is caller text. */
function entryFor(lifetimes: ClientLifetimeMap, clientId: string) {
  return Object.hasOwn(lifetimes, clientId) ? lifetimes[clientId] : undefined;
}

/** The access and refresh TTLs for `clientId`: its entry, field by field, over the global values. */
function pairLifetimesFor(lifetimes: ClientLifetimeMap, clientId: string): PairLifetimes {
  const entry = entryFor(lifetimes, clientId);
  return {
    accessTtlSeconds: entry?.accessTtlSeconds ?? accessTtlSeconds(),
    refreshTtlSeconds: entry?.refreshTtlSeconds ?? refreshTtlSeconds(),
  };
}

/**
 * The chain bound for a login by `clientId`: its entry's, else AS_REFRESH_CHAIN_MAX_SECONDS. Read
 * only when a chain starts, so a refusal of the global value lands on logins that use it, and
 * never on refreshes.
 */
function chainMaxSecondsFor(lifetimes: ClientLifetimeMap, clientId: string): number {
  return entryFor(lifetimes, clientId)?.refreshChainMaxSeconds ?? refreshChainMaxSeconds();
}

/**
 * Validated replay grace window, read from AS_REFRESH_REPLAY_GRACE_SECONDS.
 *
 * **Substitutes and warns rather than refusing**, which is the opposite of `refreshChainMaxSeconds`
 * above, and the difference is what a refusal would actually cost. That one is read at most once per login,
 * in a branch that answers 503 — the refusal reaches the operator, and a login is the thing being
 * protected. This one is read on a path whose caller catches everything, precisely so a failed
 * audit write cannot change the client's answer; a throw here would therefore surface as nothing at
 * all, leaving the detector configured and inert while every refused refresh logged an error. A
 * default that warns loudly and keeps detecting is the better failure.
 *
 * `MAX_REPLAY_GRACE_SECONDS` is a units check, not a policy: an hour is already orders of magnitude
 * beyond any client retry, so a larger value is a seconds-vs-milliseconds slip, and honouring it
 * would leave the detector configured and inert. What a wrong value here can cost is bounded by
 * that ceiling; the widest chain bound that would pass `refreshChainMaxSeconds`' own validation
 * outlives the deployment, which is why that one refuses instead of substituting.
 */
function refreshReplayGraceSeconds(): number {
  const raw = optionalEnv("AS_REFRESH_REPLAY_GRACE_SECONDS");
  if (!raw) {
    return DEFAULT_REFRESH_REPLAY_GRACE_SECONDS;
  }
  const parsed = Number(raw);
  if (!Number.isFinite(parsed) || parsed < 0 || parsed > MAX_REPLAY_GRACE_SECONDS) {
    logger.warn(
      { configured: raw, using: DEFAULT_REFRESH_REPLAY_GRACE_SECONDS },
      "token: AS_REFRESH_REPLAY_GRACE_SECONDS is not a usable number of seconds; using the default",
    );
    return DEFAULT_REFRESH_REPLAY_GRACE_SECONDS;
  }
  return parsed;
}

/**
 * What a refused rotation means BEYOND the refusal, and what it costs.
 *
 * Every branch here ends in the same `invalid_grant` the caller was already going to send — this
 * decides what the instance RECORDS and whether the chain survives, and deliberately not what the
 * client is told. Telling a client which of "unknown", "expired", "revoked" and "already spent" it
 * hit would hand an attacker holding a stolen token a probe for whether it is worth replaying.
 *
 * A token with no `rotated_at` is not a replay: unknown, expired, administratively revoked, or on
 * a chain that reached its absolute end. None of those is evidence of anything and none is
 * recorded here.
 *
 * Nothing in here can fail the request, which is why the whole body is wrapped by its caller. The
 * ordering inside is chosen so the record cannot overstate: the chain is ended FIRST and the count
 * it actually took is what gets written, rather than writing an intention and hoping.
 */
async function judgeRefusedRotation(db: NeonClient, token: string): Promise<void> {
  const presented = await findRotatedToken(db, token);
  if (!presented) {
    return;
  }

  const grace = refreshReplayGraceSeconds();
  const graced = presented.secondsSinceRotation <= grace;
  const tokensRevoked = graced ? 0 : await endRefreshChain(db, presented.chainId);

  // Logged BEFORE the record is written. The upsert below is the one statement here that can fail,
  // and its caller's handler sees only an error — so emitting the identifying fields first is what
  // leaves a trail on the single path where the table this feature exists for is unavailable.
  logger.warn(
    {
      token_id: presented.tokenId,
      chain_id: presented.chainId,
      profile_id: presented.profileId,
      client_id: presented.clientId,
      seconds_since_rotation: presented.secondsSinceRotation,
      grace_seconds: grace,
      graced,
      tokens_revoked: tokensRevoked,
    },
    graced
      ? "token: a rotated refresh token was presented again inside the grace window — refused as a client retry, chain left live"
      : tokensRevoked > 0
        ? "token: a rotated refresh token was presented again — the chain has been ended"
        : // Say which. The chain is ended either way — the marker went down in the same statement —
          // but "we signed a user out" and "there was nothing live left to take" are different
          // events, and reporting both in the words of the first is the failure
          // `standing_service::apply` already refuses to make in the other direction.
          "token: a rotated refresh token was presented again — the chain is ended, and held no live token to revoke",
  );

  await recordRefreshReplay(db, { presentation: presented, graced, tokensRevoked });
}

function badRequest(reason: string): Response {
  return new Response(reason, { status: 400 });
}

/** This instance's configuration does not let it serve the request. */
function serviceUnavailable(reason: string): Response {
  return failedWith("misconfigured", new Response(reason, { status: 503 }));
}

const messageOf = (err: unknown): string => (err instanceof Error ? err.message : String(err));

/** The database did not answer a browser's request. Nothing was decided about the sign-in. */
function storeUnavailable(where: string, err: unknown): Response {
  logger.error({ err: messageOf(err) }, `${where}: the database did not answer`);
  return failedWith("store_error", serviceUnavailable("sign-in is temporarily unavailable"));
}

/** No SAML connection is active, which is so wherever people sign in another way. */
function noActiveIdp(): Response {
  return failedWith("no_active_connection", serviceUnavailable("no active IdP configured"));
}

/** The active SAML connection or, when there is none to use, the answer to the request. */
async function activeIdp(db: NeonClient, where: string): Promise<SamlIdpRow | Response> {
  try {
    return (await loadActiveIdp(db)) ?? noActiveIdp();
  } catch (storeErr) {
    return storeUnavailable(where, storeErr);
  }
}

function redirect(location: string): Response {
  return new Response(null, { status: 302, headers: { location } });
}

function isValidUrl(value: string): boolean {
  try {
    new URL(value);
    return true;
  } catch {
    return false;
  }
}

/**
 * `GET /oauth/authorize` — the OAuth entry point. Validates the PKCE authorize request, stashes it
 * as a pending flow keyed by a fresh opaque relay_state, and hands off to the upstream login: the
 * OIDC login while an OIDC connector is active (`kb_oidc_idp`), the SAML login otherwise.
 */
export async function handleAuthorize(req: Request, db: NeonClient): Promise<Response> {
  const params = new URL(req.url).searchParams;
  const responseType = params.get("response_type");
  const clientId = params.get("client_id");
  const redirectUri = params.get("redirect_uri");
  const codeChallenge = params.get("code_challenge");
  const codeChallengeMethod = params.get("code_challenge_method");
  const state = params.get("state");

  if (responseType !== "code") {
    return badRequest("response_type must be 'code'");
  }
  if (!clientId) {
    return badRequest("client_id is required");
  }
  if (!redirectUri || !isValidUrl(redirectUri)) {
    return badRequest("redirect_uri is required and must be a valid URL");
  }
  if (!codeChallenge) {
    return badRequest("code_challenge is required");
  }
  if (codeChallengeMethod !== "S256") {
    return badRequest("code_challenge_method must be 'S256'");
  }
  if (!state) {
    return badRequest("state is required");
  }

  noteClient(req, clientId);
  const registry = loadClientRegistry();
  if (!isRedirectUriAllowed(registry, clientId, redirectUri)) {
    return failedWith("unregistered_client", badRequest("unregistered client_id or redirect_uri"));
  }

  // Checked here as well as at the token endpoint so a bad value stops a login before the user is
  // sent through the identity provider, rather than after.
  try {
    loadClientLifetimes();
  } catch (configErr) {
    logger.error(
      { err: configErr instanceof Error ? configErr.message : String(configErr) },
      "authorize: per-client token lifetimes could not be validated; refusing to start a login",
    );
    return serviceUnavailable("token lifetimes are misconfigured");
  }

  // RFC 8707: a caller may name the resource it wants a token FOR. MCP clients always do (they
  // read `resource` off the protected-resource metadata); the CLI sends the same fact under
  // Auth0's `audience` parameter name. An instance serves two audiences — the API audience and,
  // when `MCP_AUDIENCE` is set, the MCP surface's own resource indicator — so a requested
  // audience is validated against that set and stored on the flow, and the mint stamps the
  // token with exactly what was requested. Before this, both parameters were dropped and every
  // token carried AS_AUDIENCE, which is precisely the mismatch that makes a strict MCP client
  // refuse the flow: the metadata promises one resource and the mint delivers another.
  // Fail-closed on anything the instance does not serve, per the same discipline as the
  // redirect-URI allowlist above. The set is `servedAudiences()` — shared with the refresh
  // chain's write-time check in `storeRefreshToken`, so the audience authorize accepts is the
  // audience a chain is allowed to carry, by construction.
  const requestedAudience = params.get("resource")?.trim() || params.get("audience")?.trim() || "";
  let audience = requireEnv("AS_AUDIENCE");
  if (requestedAudience) {
    if (!servedAudiences().includes(requestedAudience)) {
      return failedWith(
        "resource_not_served",
        badRequest("requested resource is not served by this authorization server"),
      );
    }
    audience = requestedAudience;
  }

  const relayState = newOpaqueToken();
  let oidc: boolean;
  try {
    oidc = (await loadActiveConnector(db)) !== null;
    await createPendingFlow(db, {
      relayState,
      clientId,
      redirectUri,
      codeChallenge,
      codeChallengeMethod: "S256",
      oauthState: state,
      audience,
      expiresAt: new Date(Date.now() + PENDING_FLOW_TTL_SECONDS * 1000),
      pendingStatus: oidc ? "pending_oidc" : "pending_saml",
    });
  } catch (storeErr) {
    // A flow stored all the same is one nobody was told of, and expires unused.
    return storeUnavailable("authorize", storeErr);
  }

  // The OIDC login sets a cookie its callback reads, so it is served on the issuer's origin, where
  // the callback is, whichever of this server's origins the request arrived on.
  const login = oidc ? issuerUrl("/oauth/oidc/login") : "/oauth/saml/login";
  return redirect(`${login}?rs=${encodeURIComponent(relayState)}`);
}

/** `GET /oauth/saml/login` — redirects the browser to the configured IdP's SSO endpoint. */
export async function handleSamlLogin(req: Request, db: NeonClient): Promise<Response> {
  const rs = new URL(req.url).searchParams.get("rs");
  if (!rs) {
    return badRequest("rs is required");
  }

  const idp = await activeIdp(db, "SAML login");
  if (idp instanceof Response) {
    return idp;
  }

  const location = await buildLoginRedirect(idp, rs);
  return redirect(location);
}

/** Waits for an ACS statement, naming a failure of the store apart from what the store answered. */
async function fromStore<T>(statement: Promise<T>): Promise<T> {
  try {
    return await statement;
  } catch (err) {
    throw err instanceof ReplayError || err instanceof NoPendingFlow
      ? err
      : failingWith("store_error", err);
  }
}

/** Why the ACS turned a sign-in down. The browser is told the same thing for all of them. */
async function acsFailure(err: unknown, idp: SamlIdpRow): Promise<FailureCode> {
  if (err instanceof ReplayError) {
    return "assertion_replayed";
  }
  if (err instanceof NoPendingFlow) {
    return "flow_expired";
  }
  return (await signingKeysUsable(idp)) ? "assertion_rejected" : "misconfigured";
}

/**
 * `POST /oauth/saml/acs` — the SAML Assertion Consumer Service endpoint. Validates the posted
 * assertion, guards against replay, maps the profile to claims, and binds a fresh authorization
 * code to the pending flow before redirecting back to the client's redirect_uri.
 */
export async function handleSamlAcs(req: Request, db: NeonClient): Promise<Response> {
  const form = await req.formData().catch((err: unknown) => {
    throw failingWith("invalid_request", err);
  });
  const samlResponse = form.get("SAMLResponse");
  const relayState = form.get("RelayState");
  if (!samlResponse || !relayState) {
    return badRequest("SAMLResponse and RelayState are required");
  }

  const idp = await activeIdp(db, "SAML ACS");
  if (idp instanceof Response) {
    return idp;
  }

  try {
    const { profile, assertionId } = await validateAssertion(idp, String(samlResponse));
    await fromStore(guardReplay(db, assertionId, new Date(Date.now() + REPLAY_TTL_SECONDS * 1000)));
    const claims = mapProfileToClaims(profile, idp);

    // Phase 2: reconcile IdP-driven team memberships before minting. Fail-open — a provisioning
    // error must never block authentication (design spec §3.8). Its own try/catch so a reconcile
    // failure is NOT misreported as an assertion rejection by the outer catch.
    try {
      // TWO QUESTIONS, ASKED IN ORDER, AND THEY ARE NOT THE SAME QUESTION.
      //
      // First: does this IdP do group provisioning at all? `groups_attr` left NULL is the supported
      // authentication-only posture — no team membership is derived from this IdP, ever. There is
      // no reconcile to perform and nothing about that is a finding, so no call is made. Calling
      // anyway would manufacture a permanent false alarm on a whole class of deployment: the
      // reconcile channel's env vars are group-provisioning configuration, so an authentication-only
      // instance may legitimately not have them, and every login would log a reconcile failure that
      // means nothing is wrong.
      //
      // Second, only for an IdP where it IS configured: did THIS assertion carry the attribute?
      // `null` here is the narrow, actionable case — the operator configured group provisioning and
      // it did not arrive — and it is PASSED ON rather than used to skip the call. Skipping made
      // that refusal indistinguishable from a principal who never logged in: no call, no span,
      // nothing to find, and de-provisioning quietly suspended with nothing failing. The API refuses
      // the null exactly as a local branch would (`reconcile_idp_memberships` takes an `Option` and
      // returns early on `None`, adjacent to the DELETE it protects) and records that it refused, so
      // the silence becomes a queryable fact rather than an absence.
      //
      // A present-but-empty list ([]) is a signal, not the absence of one — "in no mapped groups
      // now" — and DOES revoke stale idp rows.
      if (groupProvisioningConfigured(idp)) {
        await reconcileMemberships({
          provider: `saml:${idp.idp_key}`,
          external_user_id: claims.sub,
          email: claims.email,
          email_verified: claims.email_verified,
          idp_key: idp.idp_key,
          groups: extractGroups(profile, idp),
        });
        // The heartbeat, and it is the half that is easy to leave out. Without a recorded success
        // the reader cannot tell a channel that has been failing for a week from one that failed
        // once a moment ago, because "how long has this been going on" is answered by the gap since
        // the last success and by nothing else. Only inside the `groupProvisioningConfigured`
        // branch: an authentication-only IdP makes no call, so it has no health to report and must
        // not appear to.
        await recordChannelSuccess(db, RECONCILE_CHANNEL);
      }
    } catch (reconcileErr) {
      logger.error(
        { err: reconcileErr instanceof Error ? reconcileErr.message : String(reconcileErr) },
        "SAML ACS: membership reconcile failed (fail-open, login proceeds)",
      );
      // The log line is unchanged, deliberately: enriching it was rejected twice — `idp_key` by a
      // security review as unnecessary, and per-principal detail because these failures are not
      // per-principal. This records the SYSTEMIC fact instead, at grain (channel), where something
      // reads it. `recordChannelFailure` cannot throw (see reconcile-health.ts); if it could, an
      // observability write inside this catch would escape to the outer handler and answer
      // `400 SAML assertion rejected` — a login failure caused by the thing watching for failures.
      await recordChannelFailure(db, RECONCILE_CHANNEL, reconcileErr);
    }

    // Who this login is, so the refresh chain the token endpoint is about to mint carries an owner
    // an administrator can end. Fail-open on its own, exactly like the reconcile above and for the
    // same reason (design spec §3.8): a principal we could not name must still be able to sign in.
    // The cost of failing is bounded and stated — that chain is outside the standing hook's reach
    // until its next rotation re-resolves it, and is held by its absolute lifetime meanwhile.
    let profileId: string | null = null;
    try {
      profileId = (
        await resolvePrincipal({
          external_user_id: claims.sub,
          email: claims.email,
          email_verified: claims.email_verified,
        })
      ).profile_id;
      // Recorded the way the reconcile above records, and neither write can throw.
      await recordChannelSuccess(db, RESOLVE_CHANNEL);
    } catch (resolveErr) {
      logger.error(
        { err: resolveErr instanceof Error ? resolveErr.message : String(resolveErr) },
        "SAML ACS: principal resolve failed (fail-open, login proceeds without a chain owner)",
      );
      await recordChannelFailure(db, RESOLVE_CHANNEL, resolveErr);
    }

    const code = newOpaqueToken();
    const { redirectUri, oauthState } = await fromStore(
      bindCodeToFlow(db, String(relayState), {
        code,
        claims,
        expiresAt: new Date(Date.now() + CODE_TTL_SECONDS * 1000),
        profileId,
      }),
    );

    const u = new URL(redirectUri);
    u.searchParams.set("code", code);
    u.searchParams.set("state", oauthState);
    return redirect(u.toString());
  } catch (err) {
    // The sign-in goes no further, so neither the assertion nor the code can be used twice. Either
    // may already be recorded as used, and then the person has to sign in again from the start.
    if (isStoreError(err)) {
      return storeUnavailable("SAML ACS", err);
    }
    // node-saml errors can embed assertion XML (NameID, email, other PII) in their message/stack --
    // log only the message, never the full error object.
    logger.error(
      { err: err instanceof Error ? err.message : String(err) },
      "SAML ACS: assertion rejected",
    );
    return failedWith(await acsFailure(err, idp), badRequest("SAML assertion rejected"));
  }
}

/** The `/oauth/token` success response body (RFC 6749 §5.1). */
interface TokenResponse {
  access_token: string;
  token_type: "Bearer";
  expires_in: number;
  /**
   * Absent when the principal's admission has ended. RFC 6749 §5.1 makes this OPTIONAL, and the
   * distinction is deliberate rather than an error: such a principal may still hold a short-lived
   * access token — they need one to reach the ungated join-request and review-request surface —
   * but they do not get a renewable session to carry it forward.
   */
  refresh_token?: string;
}

/** The `/oauth/token` success body for client_credentials — no refresh token (RFC 6749 §4.4.3). */
interface MachineTokenResponse {
  access_token: string;
  token_type: "Bearer";
  expires_in: number;
}

/** An RFC 6749 §5.2 OAuth error response body. */
interface OAuthErrorBody {
  error: string;
  error_description?: string;
}

function oauthJson(
  body: TokenResponse | MachineTokenResponse | OAuthErrorBody,
  status: number,
  headers: Record<string, string> = {},
): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", "cache-control": "no-store", ...headers },
  });
}

function oauthError(
  error: FailureCode,
  status = 400,
  headers: Record<string, string> = {},
): Response {
  return failedWith(error, oauthJson({ error }, status, headers));
}

/**
 * Mints an access token + a fresh opaque refresh token for `claims`, persists the refresh token
 * (scoped to `clientId`), and returns the RFC 6749 §5.1 success body. Shared by both the
 * authorization_code and refresh_token grants in `handleToken`.
 *
 * `chain` is the load-bearing parameter, and all of its inherited halves work the same way: the
 * authorization_code grant computes a fresh deadline and passes `id: null` (start a chain), and the
 * refresh grant passes back the deadline, the identity, and the audience it read off the token it
 * rotated. There is deliberately no default on any of them — a caller that omits one fails to
 * compile rather than choosing a deadline, forking a chain, or switching the session's audience,
 * by accident.
 *
 * The audience is the RFC 8707 resource the chain's login was authorized for: it is stamped into
 * the access token's `aud` AND onto the chain row, so every successor mint stays on the audience
 * the flow originally asked for. `null` (a chain with no recorded audience) mints the instance
 * audience and stores NULL — the fallback chains predating the column have always had.
 */
async function issueTokenPair(
  db: NeonClient,
  claims: MintedClaims | RefreshedClaims,
  clientId: string,
  chain: {
    id: string | null;
    expiresAt: string;
    profileId: string | null;
    audience: string | null;
  },
  lifetimes: PairLifetimes,
): Promise<TokenResponse> {
  const accessToken = await mintAccessToken(claims, chain.audience, lifetimes.accessTtlSeconds);
  const refreshToken = newOpaqueToken();
  const chainId = await storeRefreshToken(db, {
    token: refreshToken,
    clientId,
    claims,
    expiresAt: new Date(Date.now() + lifetimes.refreshTtlSeconds * 1000),
    chainExpiresAt: chain.expiresAt,
    chainId: chain.id,
    profileId: chain.profileId,
    audience: chain.audience,
  });

  if (chainId === null) {
    // Say so. The Rust side warns when a terminal transition ends no chains precisely because a
    // refusal must not report success in the same words as a success; this is the same event seen
    // from the other end, and leaving it silent would make a non-renewable session indistinguishable
    // from an ordinary one until the client's next refresh fails minutes later.
    logger.info(
      { profile_id: chain.profileId, client_id: clientId },
      "token: admission has ended for this principal — access token issued, no chain minted",
    );
  }

  return {
    access_token: accessToken,
    token_type: "Bearer",
    expires_in: lifetimes.accessTtlSeconds,
    ...(chainId !== null ? { refresh_token: refreshToken } : {}),
  };
}

/** Reads client credentials from HTTP Basic (preferred, RFC 6749 §2.3.1) or the form body. */
function readClientCredentials(
  req: Request,
  form: FormData,
): { clientId: string; clientSecret: string } | null {
  const auth = req.headers.get("authorization");
  if (auth?.startsWith("Basic ")) {
    const decoded = Buffer.from(auth.slice("Basic ".length), "base64").toString("utf8");
    const sep = decoded.indexOf(":");
    if (sep > 0) {
      return { clientId: decoded.slice(0, sep), clientSecret: decoded.slice(sep + 1) };
    }
  }
  const clientId = String(form.get("client_id") ?? "");
  const clientSecret = String(form.get("client_secret") ?? "");
  return clientId && clientSecret ? { clientId, clientSecret } : null;
}

/** The client_credentials grant. It spends nothing, so a client may send the request again. */
async function machineToken(req: Request, form: FormData, db: NeonClient): Promise<Response> {
  const creds = readClientCredentials(req, form);
  if (!creds) {
    return oauthError("invalid_request");
  }
  if (await verifyMachineSecret(db, creds.clientId, creds.clientSecret)) {
    noteClient(req, creds.clientId, true);
    await touchMachineLastSeen(db, creds.clientId);
    const accessToken = await mintMachineAccessToken(creds.clientId);
    return oauthJson(
      { access_token: accessToken, token_type: "Bearer", expires_in: accessTtlSeconds() },
      200,
    );
  }
  // Not a machine principal. A DCR-registered (Connect) client mints the same claim shape
  // plus the scope it asked for — the through-path probe's measurement — and only while the
  // instance has the Connect class open (`connectClassEnabled`); closed, its credentials are
  // not looked up and the answer is the same `invalid_client` as an unknown client. Its
  // registered grants gate the mint (the store's own record, not an env allowlist), and the
  // requested scope rides the token verbatim: enscoping is Phase 1's decision, measured here.
  if (
    (await connectClassEnabled()) &&
    (await verifyDcrClientSecret(db, creds.clientId, creds.clientSecret))
  ) {
    noteClient(req, creds.clientId, true);
    const grants = await dcrClientGrants(db, creds.clientId);
    if (!grants?.includes("client_credentials")) {
      return oauthError("unauthorized_client", 401);
    }
    const scope = String(form.get("scope") ?? "").trim();
    const accessToken = await mintMachineAccessToken(creds.clientId, scope || undefined);
    return oauthJson(
      { access_token: accessToken, token_type: "Bearer", expires_in: accessTtlSeconds() },
      200,
    );
  }
  return oauthError("invalid_client", 401);
}

/**
 * `POST /oauth/token` — exchanges an authorization code (grant_type=authorization_code) or an
 * existing refresh token (grant_type=refresh_token) for a fresh access token + refresh token pair.
 * Both grants issue the pair via `issueTokenPair`; the refresh grant rotates (single-use) via
 * `rotateRefreshToken`. The client_credentials grant mints an access-token-only response for a
 * temper-issued machine principal (Phase B1).
 */
export async function handleToken(req: Request, db: NeonClient): Promise<Response> {
  // RFC 6749 §4: the token endpoint takes `application/x-www-form-urlencoded`. A client sending
  // JSON (as Auth0 tolerates) makes `formData()` throw — without this guard that surfaces as a 500,
  // which reads to the caller as "the server is broken" rather than "you encoded the request wrong".
  let form: FormData;
  try {
    form = await req.formData();
  } catch {
    return oauthError("invalid_request");
  }
  const grantType = String(form.get("grant_type") ?? "");
  noteGrantType(req, grantType);

  // Read before either user grant spends anything — a code, or a rotation that revokes the token
  // presented — so a refusal here costs the client nothing it can't retry once the value is fixed.
  // The value is refused as a whole, whichever client is asking.
  let lifetimes: ClientLifetimeMap = {};
  if (grantType === "authorization_code" || grantType === "refresh_token") {
    try {
      lifetimes = loadClientLifetimes();
    } catch (configErr) {
      logger.error(
        { err: configErr instanceof Error ? configErr.message : String(configErr) },
        "token: per-client token lifetimes could not be validated; refusing to mint on lifetimes nobody can state",
      );
      return oauthError("temporarily_unavailable", 503);
    }
  }

  if (grantType === "authorization_code") {
    const code = form.get("code");
    const codeVerifier = form.get("code_verifier");
    const clientId = String(form.get("client_id") ?? "");
    noteClient(req, clientId);
    if (!code || !codeVerifier || !clientId) {
      return oauthError("invalid_request");
    }

    // As in the refresh grant below: `null` is a refusal and the only thing answered
    // `invalid_grant`; a THROW is the store failing to answer, which says nothing about the code.
    let consumed: Awaited<ReturnType<typeof consumeCode>>;
    try {
      consumed = await consumeCode(db, String(code), String(codeVerifier), clientId);
    } catch (consumeErr) {
      logger.error(
        { err: consumeErr instanceof Error ? consumeErr.message : String(consumeErr) },
        "token: the token store did not answer the code exchange — answering temporarily_unavailable, not invalid_grant",
      );
      return oauthError("temporarily_unavailable", 503);
    }
    if (consumed === null) {
      return oauthError("invalid_grant");
    }

    // A fresh login starts a NEW chain, and this is the only place a chain deadline is computed —
    // which is also the only place the global bound is parsed, so a bad value lands HERE and
    // only here. Refusing an unusable value is right; letting the refusal escape as an uncaught
    // 500 is not. It would be a platform error with no reason attached, on new logins only, while
    // existing sessions kept rotating — the hardest possible shape to attribute to a typo in an
    // environment variable.
    let chainDeadline: string;
    try {
      chainDeadline = new Date(
        Date.now() + chainMaxSecondsFor(lifetimes, clientId) * 1000,
      ).toISOString();
    } catch (configErr) {
      logger.error(
        { err: configErr instanceof Error ? configErr.message : String(configErr) },
        "token: refresh-chain bound is unusable; refusing to mint a session on a bound nobody can state",
      );
      return oauthError("temporarily_unavailable", 503);
    }

    //
    // Login is never refused on admission — a principal whose standing has ended still needs a
    // token to reach the ungated review-request surface. What they do not get is a renewable
    // session: `storeRefreshToken`'s predicate declines to mint the chain, so the response carries
    // an access token and no refresh token, and the revoke that ended their standing is not undone
    // by their next sign-in.
    let pair: TokenResponse;
    try {
      pair = await issueTokenPair(
        db,
        consumed.claims,
        clientId,
        {
          // A fresh login starts a chain, so it has no identity to inherit — `storeRefreshToken`
          // roots the new one at this very token.
          id: null,
          expiresAt: chainDeadline,
          profileId: consumed.profileId,
          // The audience the flow was authorized for — what the PRM promised and the caller
          // requested. Stamped onto the chain so every rotation mints it too; the refresh grant
          // below reads it back off the token it rotates rather than re-deriving it.
          audience: consumed.audience,
        },
        pairLifetimesFor(lifetimes, clientId),
      );
    } catch (issueErr) {
      // The code is spent and stays spent, so a retry is refused and the person signs in again. A
      // refresh token stored all the same was never sent to anyone.
      logger.error(
        { err: messageOf(issueErr) },
        "token: could not issue the pair for a redeemed code (config or store fault)",
      );
      return oauthError("temporarily_unavailable", 503);
    }
    return oauthJson(pair, 200);
  }

  if (grantType === "refresh_token") {
    const refreshToken = form.get("refresh_token");
    if (!refreshToken) {
      return oauthError("invalid_request");
    }

    // Two different failures, and only one of them is about the grant. `null` is the rotation
    // guard matching no row — unknown, spent, revoked, expired, or chain ended — and is the only
    // thing answered `invalid_grant`. A THROW is the store failing to answer (a Neon connection
    // error, a timeout the driver surfaces, a cold start), which says nothing about the token;
    // answering it `invalid_grant` would tell a client holding a live grant that it is dead, and
    // the API's Slack grant vault would tell its user to reconnect over an AS blip. It is answered
    // `temporarily_unavailable`, as the issue leg below answers its own infrastructure faults, and
    // the refusal judge is not run — there is no refusal to judge.
    //
    // A guard that committed before its reply was lost is indistinguishable here from one that
    // never ran, and is not tidied: clearing a fresh rotation mark would equally clear the mark of
    // a concurrent refresh that won, hiding a real replay. The client's retry instead meets a token
    // this instance rotated, with no successor, and the replay judge decides it on its real age —
    // inside the grace window it is filed as a client retry, outside it as a hostile replay that
    // ends a chain holding nothing live (`tokens_revoked = 0`). The session is lost either way, as
    // it is after a lost success response. `Retry-After` asks the client to come back soon, which
    // is usually inside the default window; `ROTATION_RETRY_AFTER_SECONDS` says when it is not.
    let rotated: Awaited<ReturnType<typeof rotateRefreshToken>>;
    try {
      rotated = await rotateRefreshToken(db, String(refreshToken));
    } catch (rotateErr) {
      logger.error(
        { err: rotateErr instanceof Error ? rotateErr.message : String(rotateErr) },
        "token: the token store did not answer the refresh rotation — answering temporarily_unavailable, not invalid_grant",
      );
      return oauthError("temporarily_unavailable", 503, {
        "retry-after": String(ROTATION_RETRY_AFTER_SECONDS),
      });
    }
    if (rotated === null) {
      // The refusal is settled; what follows only decides what is RECORDED and whether a chain
      // survives. It is wrapped because a failure to write an audit row must not convert a
      // well-formed `invalid_grant` into an unattributed 500 — the client's answer is the same
      // either way, and losing the signal is a smaller harm than answering the wrong error to
      // every refused refresh. The loss is itself reported, because an audit surface that can go
      // quiet without saying so is worse than one that is absent.
      try {
        await judgeRefusedRotation(db, String(refreshToken));
      } catch (judgeErr) {
        logger.error(
          { err: judgeErr instanceof Error ? judgeErr.message : String(judgeErr) },
          "token: could not record or act on a refused rotation — a replay may have gone unrecorded",
        );
      }
      return oauthError("invalid_grant");
    }

    // A chain minted during a fail-open login, or by a binary that predates the owner column,
    // carries none. Re-resolve here so the successor — the row that will actually be presented
    // next — carries the owner, rather than waiting out the chain's remaining lifetime.
    //
    // THIS HEALS A TRANSIENT FAILURE ONLY, and the distinction is the whole difference between a
    // blip and a deployment that never had the mechanism. An unset or mis-pathed
    // `INTERNAL_RESOLVE_URL`, or a secret the API disagrees with, throws here exactly as it threw
    // at the ACS — deterministically, every time. Such a deployment mints ownerless chains
    // forever, the admission gate below is skipped for every one of them, and
    // `standing_service::apply`'s hook matches nothing. What reports it is the `principal_resolve`
    // health channel, which both call sites write and the health cron reads (one occurrence of
    // either cause is sustained), and the Rust-side warning when a terminal transition ends zero
    // chains.
    noteClient(req, rotated.clientId);
    let profileId = rotated.profileId;
    if (profileId === null) {
      try {
        profileId = (
          await resolvePrincipal({
            external_user_id: rotated.claims.sub,
            email: rotated.claims.email,
            // Unknown, not false: a refresh says nothing about the address.
            email_verified: null,
          })
        ).profile_id;
        await recordChannelSuccess(db, RESOLVE_CHANNEL);
      } catch (resolveErr) {
        logger.error(
          { err: resolveErr instanceof Error ? resolveErr.message : String(resolveErr) },
          "token: chain owner re-resolve failed (chain stays bounded by its absolute lifetime)",
        );
        await recordChannelFailure(db, RESOLVE_CHANNEL, resolveErr);
      }
    }

    // The issue/store leg is server-side and can throw — the chain-audience check in
    // `storeRefreshToken` on config drift, or the mint's own env reads. But the rotation guard has
    // ALREADY revoked and marked the presented token by the time it runs, so letting the throw
    // escape would answer a platform 500 that names nothing, leave the row claiming a rotation
    // that produced no successor, and turn the client's next retry into a recorded replay — a
    // deployment fault reported as a theft. Answer `temporarily_unavailable` instead: the client
    // retries when the operator has fixed the config, and the mark is withdrawn best-effort, by
    // the same reasoning as the admission-decline branch below.
    let pair: TokenResponse;
    try {
      pair = await issueTokenPair(
        db,
        rotated.claims,
        rotated.clientId,
        {
          // Handed back UNCHANGED — all of them. The deadline is what makes the bound absolute; the
          // identity is what lets a later replay of ANY token in this chain reach the live one; the
          // audience is what keeps a refreshed session on the resource its login was authorized for.
          id: rotated.chainId,
          expiresAt: rotated.chainExpiresAt,
          profileId,
          audience: rotated.audience,
        },
        pairLifetimesFor(lifetimes, rotated.clientId),
      );
    } catch (issueErr) {
      logger.error(
        { err: issueErr instanceof Error ? issueErr.message : String(issueErr) },
        "token: could not issue the refreshed pair after a successful rotation (config or store fault)",
      );
      try {
        await unmarkRotation(db, rotated.tokenId);
      } catch (unmarkErr) {
        logger.error(
          { err: unmarkErr instanceof Error ? unmarkErr.message : String(unmarkErr) },
          "token: could not withdraw the rotation mark from a failed issue — a later retry may be reported as a replay",
        );
      }
      return oauthError("temporarily_unavailable", 503);
    }

    // No successor chain means the admission predicate inside the INSERT declined — the principal's
    // standing has reached a terminal. Refused HERE rather than only at the API gate the access
    // token would later meet. `denied` and `requested` principals pass that predicate on purpose;
    // it asks whether admission has ENDED, not whether it was ever granted.
    if (!pair.refresh_token) {
      // Withdraw the rotation mark before answering. The guard above already revoked and marked the
      // presented token, and the admission predicate declined only afterwards — so the row is left
      // claiming a rotation that produced no successor. A de-provisioned user whose client retries
      // once would then be reported as a replay, naming them in the operator's view under a hostile
      // count: the same false theft report the administrative revokers are held away from, arrived
      // at from the other side. Best-effort — this answer is settled, and failing to tidy the mark
      // must not turn it into a 500.
      try {
        await unmarkRotation(db, rotated.tokenId);
      } catch (unmarkErr) {
        logger.error(
          { err: unmarkErr instanceof Error ? unmarkErr.message : String(unmarkErr) },
          "token: could not withdraw the rotation mark from a refused rotation — a later retry may be reported as a replay",
        );
      }
      return oauthError("invalid_grant");
    }

    return oauthJson(pair, 200);
  }

  if (grantType === "client_credentials") {
    try {
      return await machineToken(req, form, db);
    } catch (machineErr) {
      logger.error(
        { err: messageOf(machineErr) },
        "token: could not serve a client_credentials grant (config or store fault)",
      );
      return oauthError("temporarily_unavailable", 503);
    }
  }

  return oauthError("unsupported_grant_type");
}

/** `GET /oauth/saml/metadata` — serves this instance's SP metadata XML for IdP-side configuration. */
export async function handleSamlMetadata(_req: Request, db: NeonClient): Promise<Response> {
  const idp = await activeIdp(db, "SAML metadata");
  if (idp instanceof Response) {
    return idp;
  }

  return new Response(buildSpMetadata(idp), {
    status: 200,
    headers: { "content-type": "application/xml" },
  });
}
