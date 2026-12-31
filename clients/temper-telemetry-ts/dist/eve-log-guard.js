/**
 * Keeps provider, tool and request text out of the log records eve writes to the console.
 *
 * `tracePolicy` governs spans and the error objects eve logs in a session. This applies one rule to
 * the whole record, in or out of a session: ids, codes and names are printed, free text is not.
 *
 * **Everything is withheld unless it is listed here.** A record keeps its namespace, its line if that is
 * one of {@link EVE_SAFE_LINES}, and the listed fields whose value is a number, a boolean or a single
 * token; an error type must also be a known one. `withheld` counts the fields left out. So a line or field eve adds later is dropped, not printed.
 *
 * It sits on the console because eve offers no hook, and because eve chooses retry and recovery from the
 * provider's error text: changing the error itself would change what the agent does.
 */
/** The start of every record eve's logger writes: `[eve:<namespace>] <line>`. */
const EVE_RECORD = /^\[eve:([\w.-]{1,80})\] ([\s\S]*)$/;
const WITHHELD_LINE = '[line withheld]';
/**
 * The lines printed as they are: fixed text in eve, for what an operator of these agents acts on. Each
 * agent's tests check that eve still contains every one.
 */
export const EVE_SAFE_LINES = new Set([
    // model calls
    'tool-loop stream error',
    'model call failed terminally',
    'model call failed — parking session for retry by the user',
    'model call failed transiently — retrying',
    'workflow stream write failed — parking session for retry by the user',
    'empty model response; reissuing the model call',
    'disabling unsupported provider tool(s); retrying step',
    'suppressing model retry after eager settlement failure',
    'manual session compaction failed',
    "The model's own compaction failed, so eve summarizes the history as text",
    'AI Gateway model catalog fetch failed; using fallback',
    // model calls that cannot succeed until someone changes the configuration: eve's `<name>: <message>`
    'AI Gateway authentication failed: AI Gateway received no credentials.',
    'AI Gateway authentication failed: AI Gateway rejected the provided API key.',
    'AI Gateway authentication failed: AI Gateway rejected the OIDC token.',
    'Model provider API key missing: The model provider could not load an API key.',
    'Model not found: The requested model is not available.',
    'Model capability not supported: The selected model does not support a capability this agent uses (a tool type, modality, or feature).',
    // tools and connections
    'tool execution failed',
    'tool call failed',
    'failed to load connection tools',
    // sessions and schedules
    'turn failed',
    'workflow loop threw — ending the session failed',
    'failed to start workflow run',
    'failed to dispatch session command',
    'callback delivery failed',
    'schedule background task failed',
    // channels
    'adapter event handler threw — event swallowed',
    'channel handler threw',
    'channel background task failed',
    'event handler failed',
    'slack inbound verification failed',
    'received a duplicate event',
    'startTyping threw — swallowed',
    'assistant.threads.setStatus returned not-ok',
    'agents.sessions.setStatus returned not-ok',
    'agents.sessions.setStatus threw',
    // telemetry
    'instrumentation flush failed',
    'Agent Runs export failed'
]);
/** Fields that say which session, call or attempt a record is about, and how it failed. */
const SAFE_FIELDS = new Set([
    'errorId', 'sessionId', 'rootSessionId', 'parentSessionId', 'childSessionId', 'turnId', 'runId',
    'callId', 'toolCallId', 'toolName', 'subagentName', 'requestId', 'interactionId', 'deliveryId',
    'eventId', 'event_id', 'eventType', 'channelId', 'scheduleId', 'generationId',
    'connection', 'status', 'statusCode', 'upstreamStatusCode', 'gatewayName', 'code',
    'errorName', 'kind', 'reason', 'failure', 'finishReason', 'attempt', 'delayMs', 'timeoutMs',
    'maxAllowed', 'withheld'
]);
/** Fields a provider's reply can fill, printed only when the value is one of {@link ERROR_TYPES}. */
const TYPE_FIELDS = new Set(['upstreamType', 'gatewayType']);
const ERROR_TYPES = new Set([
    'authentication_error', 'permission_error', 'forbidden', 'access_policy_denied',
    'rate_limit_error', 'rate_limit_exceeded', 'insufficient_funds', 'quota_for_entity_exceeded',
    'invalid_request_error', 'model_not_found', 'not_found_error', 'not_found',
    'internal_server_error', 'api_error', 'overloaded_error', 'timeout_error', 'failed_dependency', 'response_error'
]);
/** Fields holding an object that is filtered the same way. `name` is an error's class only in here. */
const NESTED_FIELDS = new Set(['error', 'details']);
/** One token: an id, a code or a class name. Text with a space in it never matches. */
const TOKEN = /^[\w.:$@/+-]{1,128}$/;
/** Slack's own error codes, such as `missing_scope`, which its channel logs as a bare `error`. */
const SLACK_CODE = /^[a-z][a-z0-9_]{0,63}$/;
function isSafeValue(value) {
    return typeof value === 'number' || typeof value === 'boolean' || (typeof value === 'string' && TOKEN.test(value));
}
function safeFields(fields, namespace, nested = false) {
    const kept = {};
    let withheld = 0;
    for (const [key, value] of Object.entries(fields)) {
        if (value === undefined)
            continue;
        if ((SAFE_FIELDS.has(key) || (nested && key === 'name')) && isSafeValue(value)) {
            kept[key] = value;
        }
        else if (TYPE_FIELDS.has(key) && ERROR_TYPES.has(value)) {
            kept[key] = value;
        }
        else if (!nested && NESTED_FIELDS.has(key) && typeof value === 'object' && value !== null) {
            kept[key] = safeFields(value, namespace, true);
        }
        else if (key === 'error' && namespace.startsWith('slack.') && typeof value === 'string' && SLACK_CODE.test(value)) {
            kept[key] = value;
        }
        else {
            withheld += 1;
        }
    }
    return withheld === 0 ? kept : { ...kept, withheld };
}
/** The arguments to print for one console call: eve's records filtered, anything else as it came. */
function guardedArguments(args) {
    const [first, ...rest] = args;
    if (typeof first !== 'string' || !first.startsWith('[eve:'))
        return args;
    try {
        const [, namespace, line] = EVE_RECORD.exec(first) ?? [];
        if (namespace === undefined || line === undefined)
            return [`[eve:unknown] ${WITHHELD_LINE}`];
        return [
            `[eve:${namespace}] ${EVE_SAFE_LINES.has(line) ? line : WITHHELD_LINE}`,
            ...rest.map((value) => typeof value === 'object' && value !== null ? safeFields(value, namespace) : { withheld: 1 })
        ];
    }
    catch {
        return [`[eve:unknown] ${WITHHELD_LINE}`];
    }
}
const GUARDED = Symbol.for('temper.eve-log-guard');
/**
 * Install the guard on this process's console. Call it from the agent's instrumentation, which eve loads
 * before it serves anything. Calling it again does nothing, from this copy of the module or another.
 *
 * Does nothing under `eve dev` (`EVE_DEV=1`): those records stay on the developer's machine, where the
 * provider's text is what they are looking for.
 */
export function guardEveLogs() {
    if (process.env.EVE_DEV === '1')
        return;
    for (const method of ['error', 'warn', 'log', 'info', 'debug']) {
        const write = console[method];
        if (write[GUARDED])
            continue;
        const guarded = (...args) => write.apply(console, guardedArguments(args));
        console[method] = Object.assign(guarded, { [GUARDED]: true });
    }
}
