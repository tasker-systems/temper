// Request spans for the sign-in routes: one server span per request, and one client span per
// database statement, call to the upstream provider, and call to temper-api.
//
// Three rules hold here, and every span is made here so that they hold everywhere:
//
// - Only what `ATTRIBUTES` lists is recorded, and only a value its check accepts. Everything a
//   sign-in carries (codes, tokens, state, addresses, names, error text) is therefore left out
//   without anyone having to name it. Exceptions are never recorded, only a code from a fixed list.
// - Tracing never decides a response. Every telemetry step is guarded, the handler runs exactly once,
//   and what it returns or throws is passed on as it is.
// - With no OTLP endpoint configured, none of the OpenTelemetry packages is loaded.
//
// The names and attributes follow temper-api's request spans
// (`internal/development/span-field-conventions.md`).
import type { Context, Span } from "@opentelemetry/api";
import type { NeonClient } from "./db.js";
import { loadClientRegistry } from "./oauth/clients.js";
import { optionalEnv } from "./oauth/env.js";

/** `service.name`, unless `OTEL_SERVICE_NAME` names this project's Node functions something else. */
const SERVICE_NAME = "temper-sign-in";

/** The longest a function instance is kept after its response to deliver spans. */
export const FLUSH_LIMIT_MS = 5_000;

/** The sign-in routes, by their public path. */
export const ROUTES = [
  "/.well-known/oauth-authorization-server",
  "/api/auth/cli-callback",
  "/api/auth/mcp-callback",
  "/oauth/authorize",
  "/oauth/clients",
  "/oauth/jwks",
  "/oauth/logout",
  "/oauth/oidc/callback",
  "/oauth/oidc/login",
  "/oauth/oidc/logout-callback",
  "/oauth/saml/acs",
  "/oauth/saml/login",
  "/oauth/saml/metadata",
  "/oauth/token",
] as const;
export type Route = (typeof ROUTES)[number];

/**
 * Why a request did not do what it was for, and which kind of failure that is: `refused` when the
 * request, the person or the provider's answer was turned down, `failed` when this server or
 * something it depends on could not do its part.
 */
const FAILURES = {
  // The OAuth errors the token and registration endpoints answer with.
  invalid_client: "refused",
  invalid_client_metadata: "refused",
  invalid_grant: "refused",
  invalid_redirect_uri: "refused",
  invalid_request: "refused",
  temporarily_unavailable: "failed",
  unauthorized_client: "refused",
  unsupported_grant_type: "refused",
  // The rest of the sign-in.
  assertion_rejected: "refused",
  assertion_replayed: "refused",
  flow_expired: "refused",
  method_not_allowed: "refused",
  misconfigured: "failed",
  /**
   * The request needs a kind of connection, SAML or OpenID Connect, that this deployment has none
   * of active. Anyone can send one. A new sign-in is sent there only when neither kind is active.
   */
  no_active_connection: "refused",
  not_found: "refused",
  other_browser: "refused",
  /** The provider was not reached, did not work, or refused how this server asked. */
  provider_failed: "failed",
  provider_answer_rejected: "refused",
  provider_refused: "refused",
  resource_not_served: "refused",
  server_error: "failed",
  store_error: "failed",
  unhandled: "failed",
  unregistered_client: "refused",
  /** A request says the provider failed, and nothing in it shows that the provider said so. */
  unverified_provider_failure: "refused",
} as const;
export type FailureCode = keyof typeof FAILURES;

/** How a call to the database, the provider or temper-api ended when it did not succeed. */
const STEP_FAILURES = {
  /** The other side answered, and refused what it was sent. Not a fault of the call. */
  rejected: false,
  config_missing: true,
  endpoint_error: true,
  store_error: true,
  transport: true,
  unauthorized: true,
  unavailable: true,
} as const;
export type StepFailure = keyof typeof STEP_FAILURES;

const GRANT_TYPES = ["authorization_code", "client_credentials", "refresh_token", "other"] as const;
type GrantType = (typeof GRANT_TYPES)[number];

const METHODS = ["DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "_OTHER"] as const;

/** The outbound calls that get a span, and who answers them. */
const CALLS = {
  "oidc discovery": "identity-provider",
  "oidc keys": "identity-provider",
  "oidc code exchange": "identity-provider",
  "token proxy": "identity-provider",
  "principal resolve": "temper-api",
  "membership reconcile": "temper-api",
} as const;
export type Call = keyof typeof CALLS;

const oneOf =
  (allowed: readonly string[]) =>
  (value: unknown): boolean =>
    typeof value === "string" && allowed.includes(value);
const matching =
  (pattern: RegExp) =>
  (value: unknown): boolean =>
    typeof value === "string" && pattern.test(value);
const count = (value: unknown): boolean => Number.isSafeInteger(value) && (value as number) >= 0;

/** Every attribute a span may carry, and the check its value has to pass to be recorded. */
const ATTRIBUTES = {
  method: oneOf(METHODS),
  "http.route": oneOf(ROUTES),
  status: count,
  latency_ms: count,
  outcome: oneOf(["ok", "refused", "failed"]),
  error_code: oneOf([...Object.keys(FAILURES), ...Object.keys(STEP_FAILURES)]),
  grant_type: oneOf(GRANT_TYPES),
  /** Reaches a span only through `noteClient`, which refuses an id this server does not know. */
  client_id: matching(/^[!-~]{1,128}$/),
  trace_id: matching(/^[0-9a-f]{32}$/),
  parent_span_id: matching(/^[0-9a-f]{16}$/),
  trace_sampled: (value: unknown) => typeof value === "boolean",
  "peer.service": oneOf(Object.values(CALLS)),
  "db.system.name": oneOf(["postgresql"]),
  "db.operation.name": oneOf(["DELETE", "INSERT", "SELECT", "UPDATE", "WITH"]),
  "db.collection.name": matching(/^kb_[a-z_]+$/),
  /** A SQLSTATE. Every one has a digit; a driver's own code, such as `EPIPE`, may not. */
  "db.response.status_code": matching(/^(?=.*[0-9])[0-9A-Z]{5}$/),
} as const satisfies Record<string, (value: unknown) => boolean>;
type Facts = { [K in keyof typeof ATTRIBUTES]?: string | number | boolean };

/** Whether a client id is registered in `AS_CLIENTS`, or is the shared MCP client. */
function isRegisteredClient(clientId: string): boolean {
  if (clientId === optionalEnv("MCP_CLIENT_ID")) {
    return true;
  }
  try {
    return Object.hasOwn(loadClientRegistry(), clientId);
  } catch {
    return false;
  }
}

function record(span: Span, facts: Facts): void {
  for (const [name, value] of Object.entries(facts)) {
    if (value !== undefined && ATTRIBUTES[name as keyof Facts]?.(value)) {
      span.setAttribute(name, value);
    }
  }
}

/** The OAuth errors a token endpoint answers with (RFC 6749 §5.2). */
const WIRE_ERRORS = [
  "invalid_client",
  "invalid_grant",
  "invalid_request",
  "unauthorized_client",
  "unsupported_grant_type",
] as const satisfies readonly FailureCode[];

/** The OAuth error a provider's token response names, when it is one of the standard ones. */
export function wireError(body: string): FailureCode | undefined {
  const error = quietly(() => (JSON.parse(body) as { error?: unknown } | null)?.error);
  return WIRE_ERRORS.find((known) => known === error);
}

/** Why a response, or a thrown error, is a failure. */
const failures = new WeakMap<object, FailureCode>();
const requestFacts = new WeakMap<Request, Pick<Facts, "client_id" | "grant_type">>();

/** Says why `response` is a failure, for its request's span. Answers the same response, unchanged. */
export function failedWith(code: FailureCode, response: Response): Response {
  failures.set(response, code);
  return response;
}

/**
 * Notes the client a request is from, when this server knows it: a registered one, or one that
 * proved its secret (`verified`). Any other id is text a caller chose, and is dropped.
 */
export function noteClient(req: Request, clientId: string | null, verified = false): void {
  if (tracing && clientId && (verified || isRegisteredClient(clientId))) {
    requestFacts.set(req, { ...requestFacts.get(req), client_id: clientId });
  }
}

/** Notes a token request's grant type: one of those this server serves, or `other`. */
export function noteGrantType(req: Request, grantType: string | null): void {
  const known = GRANT_TYPES.find((served) => served === grantType);
  const grant_type: GrantType = known ?? "other";
  requestFacts.set(req, { ...requestFacts.get(req), grant_type });
}

const failureOfError = (err: unknown): FailureCode | undefined =>
  typeof err === "object" && err !== null ? failures.get(err) : undefined;

/** Says why `err` fails its request, for the request's span. Answers the same error, unchanged. */
export function failingWith<T>(code: FailureCode, err: T): T {
  if (typeof err === "object" && err !== null) {
    failures.set(err, code);
  }
  return err;
}

/** Whether `err` was named a store failure, by `failingWith` or by a traced database statement. */
export function isStoreError(err: unknown): boolean {
  return failureOfError(err) === "store_error";
}

/**
 * The SQLSTATE of text Postgres cannot store: bytes that are not UTF-8, or a null byte. This server
 * makes no such text, so it came with the request. No other data error is known to.
 */
const UNSTORABLE_TEXT = "22021";

/** What a request answers when a statement failed. */
const STORE_FAILURES: readonly (FailureCode | undefined)[] = [
  "store_error",
  "temporarily_unavailable",
];

/** What a request's calls leave for its span. */
interface RequestState {
  /** The calls that have not settled. */
  open: Set<Promise<unknown>>;
  /** Whether a statement was refused for text the request carried. */
  unstorableText: boolean;
  /** Whether a statement failed for any other reason. */
  storeFailed: boolean;
}

/** The OpenTelemetry side, present only once span export is on. */
interface Tracing {
  api: typeof import("@opentelemetry/api");
  shared: typeof import("@tasker-systems/temper-telemetry-ts");
  waitUntil: (promise: Promise<unknown>) => void;
  /** The context key holding the request's `RequestState`. */
  requestState: symbol;
}

let tracing: Tracing | null = null;
let starting: Promise<void> | undefined;

/** Runs a telemetry step whose failure must not reach the request. */
function quietly<T>(step: () => T): T | undefined {
  try {
    return step();
  } catch {
    return undefined;
  }
}

/** Logs a fixed line. The logger is loaded only here, so a route that needs none loads none. */
async function warn(message: string): Promise<void> {
  try {
    (await import("./logger.js")).logger.warn({}, message);
  } catch {
    // Nothing to tell it to.
  }
}

/**
 * Turns span export on when the environment asks for it. `initTelemetry` makes that decision; the
 * check here only spares an instance with no endpoint from loading the packages that would make it.
 */
async function start(): Promise<void> {
  if (
    !optionalEnv("OTEL_EXPORTER_OTLP_ENDPOINT") &&
    !optionalEnv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
  ) {
    return;
  }
  try {
    const shared = await import("@tasker-systems/temper-telemetry-ts");
    shared.initTelemetry({ serviceName: SERVICE_NAME });
    if (!shared.isTelemetryEnabled()) {
      return;
    }
    const api = await import("@opentelemetry/api");
    const { waitUntil } = await import("@vercel/functions");
    const requestState = api.createContextKey("temper sign-in request state");
    tracing = { api, shared, waitUntil, requestState };
  } catch {
    await warn("tracing: span export could not be started; requests are served without it");
  }
}

/** Settles when `work` does, or after `FLUSH_LIMIT_MS`. */
async function withinFlushLimit(work: Promise<unknown>): Promise<void> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const expired = new Promise<"expired">((resolve) => {
    timer = setTimeout(() => resolve("expired"), FLUSH_LIMIT_MS);
  });
  try {
    if ((await Promise.race([work, expired])) === "expired") {
      await warn("tracing: span flush exceeded its limit; its spans may be lost");
    }
  } finally {
    clearTimeout(timer);
  }
}

/**
 * Delivers the request's spans after its response. The platform freezes an instance once it has
 * answered, so `waitUntil` holds it until the flush settles or its limit passes. A call the handler
 * stopped waiting for is delivered too, when it settles within that limit.
 */
function deliver(t: Tracing, open: Set<Promise<unknown>>): void {
  const flush = async () => {
    await t.shared.forceFlush();
    if (open.size > 0) {
      await Promise.allSettled(open);
      await t.shared.forceFlush();
    }
  };
  t.waitUntil(withinFlushLimit(flush()).catch(() => undefined));
}

const requestStateOf = (t: Tracing, context: Context): RequestState | undefined =>
  context.getValue(t.requestState) as RequestState | undefined;

/**
 * The inbound trace ids, recorded as plain attributes. As at temper-api, a caller's trace context is
 * never a parent: these routes are open to anyone, and a parent would let a caller join any trace.
 */
function inboundTrace(t: Tracing, req: Request): Facts {
  const inbound = t.api.trace.getSpanContext(t.shared.extractContext(req.headers));
  return inbound
    ? {
        trace_id: inbound.traceId,
        parent_span_id: inbound.spanId,
        trace_sampled: (inbound.traceFlags & 1) === 1,
      }
    : {};
}

/** What a response that nothing marked with `failedWith` says by its status alone. */
function failureOfStatus(status: number): FailureCode | undefined {
  if (status >= 500) {
    return "server_error";
  }
  if (status === 404) {
    return "not_found";
  }
  if (status === 405) {
    return "method_not_allowed";
  }
  return status >= 400 ? "invalid_request" : undefined;
}

interface Ending {
  /** For a handler that threw, the 500 the platform answers with. */
  status: number;
  code: FailureCode | undefined;
}

/** Ends a request's span. */
function finish(
  t: Tracing,
  span: Span,
  req: Request,
  started: number,
  ending: Ending,
  state: RequestState,
): void {
  const { status } = ending;
  // The answer may say the store failed. The span says the request was at fault.
  const code =
    state.unstorableText && !state.storeFailed && STORE_FAILURES.includes(ending.code)
      ? "invalid_request"
      : ending.code;
  const outcome = code ? FAILURES[code] : "ok";
  try {
    record(span, {
      ...requestFacts.get(req),
      status,
      latency_ms: Math.round(performance.now() - started),
      outcome,
      error_code: code,
    });
    if (outcome === "failed") {
      span.setStatus({ code: t.api.SpanStatusCode.ERROR });
    }
  } finally {
    span.end();
  }
}

/**
 * Serves one request to a sign-in route inside its server span. `handle` runs exactly once whatever
 * tracing does, and its response or error is passed on unchanged.
 */
export async function traceRequest(
  req: Request,
  route: Route,
  handle: () => Promise<Response>,
): Promise<Response> {
  // Taken first, so that an instance's first request counts the loading of the telemetry packages.
  const startTime = Date.now();
  const started = performance.now();
  starting ??= start();
  await starting;
  const t = tracing;
  if (!t) {
    return handle();
  }

  const state: RequestState = { open: new Set(), unstorableText: false, storeFailed: false };
  const begun = quietly(() => {
    const method = METHODS.find((known) => known === req.method) ?? "_OTHER";
    const span = t.shared
      .getTracer()
      .startSpan(
        `${method} ${route}`,
        { kind: t.api.SpanKind.SERVER, root: true, startTime },
        t.api.ROOT_CONTEXT,
      );
    record(span, { method, "http.route": route, ...inboundTrace(t, req) });
    const context: Context = t.api.trace
      .setSpan(t.api.ROOT_CONTEXT, span)
      .setValue(t.requestState, state);
    return { span, context };
  });
  if (!begun) {
    return handle();
  }

  let ending: Ending = { status: 500, code: "unhandled" };
  try {
    const response = await t.api.context.with(begun.context, handle);
    ending = {
      status: response.status,
      code: failures.get(response) ?? failureOfStatus(response.status),
    };
    return response;
  } catch (err) {
    ending = { status: 500, code: failureOfError(err) ?? "unhandled" };
    throw err;
  } finally {
    quietly(() => finish(t, begun.span, req, started, ending, state));
    quietly(() => deliver(t, state.open));
  }
}

/** Runs `run` inside a client span under the request's span. Its result or error is passed on. */
async function traceStep<T>(
  t: Tracing,
  name: string,
  facts: Facts,
  run: (span: Span) => Promise<T>,
  onError: (span: Span, err: unknown) => void,
): Promise<T> {
  const active = t.api.context.active();
  const open = requestStateOf(t, active)?.open;
  const span = quietly(() => {
    // Work outside a traced request has no span to belong to.
    if (!open) {
      return undefined;
    }
    const started = t.shared.getTracer().startSpan(name, { kind: t.api.SpanKind.CLIENT }, active);
    record(started, facts);
    return started;
  });
  if (!span) {
    return run(t.api.trace.wrapSpanContext(t.api.INVALID_SPAN_CONTEXT));
  }
  const work = (async () => {
    try {
      return await t.api.context.with(t.api.trace.setSpan(active, span), run, undefined, span);
    } catch (err) {
      quietly(() => onError(span, err));
      throw err;
    } finally {
      quietly(() => span.end());
    }
  })();
  open?.add(work);
  try {
    return await work;
  } finally {
    open?.delete(work);
  }
}

function recordStepFailure(t: Tracing, span: Span, code: StepFailure): void {
  record(span, { error_code: code });
  if (STEP_FAILURES[code]) {
    span.setStatus({ code: t.api.SpanStatusCode.ERROR });
  }
}

/** What a traced call tells its span about the answer it got. */
export interface CallNotes {
  status(status: number): void;
  failed(code: StepFailure): void;
}

const NO_NOTES: CallNotes = { status() {}, failed() {} };

/**
 * Traces one outbound call. `failureOf` names the failure when `run` throws; the error itself is
 * passed on and never recorded.
 */
export function traceCall<T>(
  call: Call,
  run: (notes: CallNotes) => Promise<T>,
  failureOf: (err: unknown) => StepFailure,
): Promise<T> {
  const t = tracing;
  if (!t) {
    return run(NO_NOTES);
  }
  return traceStep(
    t,
    call,
    { "peer.service": CALLS[call] },
    (span) =>
      run({
        status: (status) => quietly(() => record(span, { status })),
        failed: (code) => quietly(() => recordStepFailure(t, span, code)),
      }),
    (span, err) => {
      if (CALLS[call] === "identity-provider") {
        failingWith("provider_failed", err);
      }
      recordStepFailure(t, span, failureOf(err));
    },
  );
}

/**
 * The trace header for a call to temper-api: the active span's `traceparent`, or nothing while
 * tracing is off. Only for temper's own services. A call to the upstream provider never carries it.
 */
export function internalTraceHeaders(): Record<string, string> {
  const traceparent = quietly(() => tracing?.shared.activeTraceparent());
  return traceparent ? { traceparent } : {};
}

/** The statement's verb and first table, read from the statement's fixed text and never its values. */
function describeStatement(text: unknown): { name: string; facts: Facts } {
  // Only a tagged template's strings are known to be fixed text.
  const fixed = Array.isArray(text) && "raw" in text ? text.join(" ") : "";
  const operation = /^\s*([a-z]+)/i.exec(fixed)?.[1]?.toUpperCase();
  const table = /\bkb_[a-z_]+/.exec(fixed)?.[0];
  return {
    name: operation && table ? `${operation} ${table}` : "postgresql",
    facts: {
      "db.system.name": "postgresql",
      "db.operation.name": operation,
      "db.collection.name": table,
    },
  };
}

/** `db` with a span per statement, or `db` itself while tracing is off. */
export function traceDb(db: NeonClient): NeonClient {
  const t = tracing;
  if (!t) {
    return db;
  }
  return new Proxy(db, {
    apply(target, self, args) {
      const { name, facts } = describeStatement(args[0]);
      const state = requestStateOf(t, t.api.context.active());
      return traceStep(
        t,
        name,
        facts,
        async () => Reflect.apply(target, self, args),
        (span, err) => {
          failingWith("store_error", err);
          const sqlstate = (err as { code?: string } | null)?.code;
          const unstorable = sqlstate === UNSTORABLE_TEXT;
          if (state) {
            state[unstorable ? "unstorableText" : "storeFailed"] = true;
          }
          record(span, { "db.response.status_code": sqlstate });
          recordStepFailure(t, span, unstorable ? "rejected" : "store_error");
        },
      );
    },
  });
}
