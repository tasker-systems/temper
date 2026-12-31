import { disableInstrumentation } from "eve/instrumentation";
import { agentRuns } from "eve/instrumentation/otel";
import { isSdkDisabled } from "@tasker-systems/temper-telemetry-ts";

/**
 * Vercel Agent Runs. eve adds this provider by itself on Vercel preview and production, and any
 * OpenTelemetry provider left on while `OTEL_SDK_DISABLED=true` stops the agent from starting (see
 * `./otel.ts`). So the switch turns Agent Runs off too.
 */
export default isSdkDisabled() ? disableInstrumentation() : agentRuns();
