/**
 * temper-telemetry-ts — shared OpenTelemetry span-export bootstrap + W3C trace-context
 * helpers for Temper's Node hops (temper-ui, eve agents), the TS analog of the Rust
 * `temper-telemetry` crate. Consumers resolve OTLP config and W3C context one same way.
 *
 * - Generic: no framework types. The SvelteKit request-span glue and the eve
 *   `instrumentation.ts` wiring live in their respective consumers. `eve-log-guard.ts` knows eve's
 *   log format and lives here because two agents share it; it does nothing until called.
 * - Published to npm as `@tasker-systems/temper-telemetry-ts`. Consumers inside this repository
 *   take its committed, compiled `dist/` through `file:` links, so one package serves consumers
 *   on three workspace-isolated toolchains (bun / npm-TS7 / npm-TS5).
 */

export {
	forceFlush,
	getTracer,
	httpInstrumentations,
	initTelemetry,
	isSdkDisabled,
	isTelemetryEnabled,
	otlpSpanProcessors,
	shouldExportSpans,
	telemetrySampler,
	type InitTelemetryOptions
} from './otel.js';
export { activeTraceparent, extractContext } from './context.js';
export { EVE_SAFE_LINES, guardEveLogs } from './eve-log-guard.js';
export { McpNegotiationStatusProcessor, negotiationKey } from './mcp-negotiation.js';
export { NEVER_RECORD_MODEL_IO } from './model-io.js';
