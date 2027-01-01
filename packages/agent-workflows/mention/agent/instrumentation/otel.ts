import { otel } from "eve/instrumentation/otel";
import {
  guardEveLogs,
  httpInstrumentations,
  isSdkDisabled,
  NEVER_RECORD_MODEL_IO,
  shouldExportSpans,
  telemetrySampler,
} from "@tasker-systems/temper-telemetry-ts";

// Here because eve loads this file at startup, before it serves anything.
guardEveLogs();

// `true` turns export off by removing the endpoint, so eve keeps running with the content rule below in
// force. The variable itself always goes: eve's tracer refuses to register while it holds any value.
// Both must happen before eve registers its tracer, which is after it loads this file.
if (isSdkDisabled()) {
  delete process.env.OTEL_EXPORTER_OTLP_ENDPOINT;
  delete process.env.OTEL_EXPORTER_OTLP_TRACES_ENDPOINT;
}
delete process.env.OTEL_SDK_DISABLED;

/**
 * Process-wide OpenTelemetry settings for the mention agent — the same shape as the steward's
 * (`../../../steward/agent/instrumentation/otel.ts`). The OTLP destination itself is `./otlp.ts`.
 *
 * eve (≥0.62) discovers `agent/instrumentation/` one provider per file — the flat
 * `agent/instrumentation.ts` this replaces fails `eve build` — and OWNS the tracer provider,
 * refusing to start if something else registered one first. So this no longer calls
 * `initTelemetry`; `temper-telemetry-ts` hands eve the pieces instead, and eve exports its own
 * agent spans through them.
 *
 * **`tracePolicy` — `NEVER_RECORD_MODEL_IO`** (`recordInputs`/`recordOutputs: false`) — this agent
 * reads a mentioning user's temper data under their own credential; do not export model I/O. Under
 * eve ≥0.62 the pin moved here from the instrumentation definition (whose `recordInputs`/
 * `recordOutputs` were removed), and it is a CEILING over every OpenTelemetry destination —
 * including Vercel Agent Runs, which eve enables by default on preview and production and which
 * otherwise records content for PUBLIC audiences, which a public Slack channel is. The constant is
 * still the one place the rule is decided, and each agent's test suite asserts the pin survived.
 * Task `019fbf24` §Item-2.
 *
 * **`instrumentations`** — undici auto-instrumentation, only when export is on (as `initTelemetry`
 * did), so the agent's outbound temper-mcp `fetch` (internal to the AI SDK, no hand-inject seam)
 * carries a per-request `traceparent` naming a real exported span. This agent's connection never
 * stamped a static `traceparent` (`connections/temper.ts` has no `headers`), so undici is
 * unambiguously the sole injector.
 *
 * **`sampler`** — always-on, deliberately ignoring an inbound `sampled` flag (`telemetrySampler`).
 *
 * **`OTEL_SDK_DISABLED`** — `true` stops our OTLP export and nothing else. This file stays on because
 * eve takes `tracePolicy` from it for more than spans: without it eve falls back to its own default,
 * which allows content for public audiences, and so stops asking the AI gateway not to keep
 * transcripts, stops setting run-data retention to 0, and stops redacting the errors it logs.
 * Vercel Agent Runs stays on too, still without model content.
 */
export default otel({
  tracePolicy: () => ({ emit: true, ...NEVER_RECORD_MODEL_IO }),
  sampler: telemetrySampler(),
  instrumentations: shouldExportSpans() ? await httpInstrumentations() : [],
});
