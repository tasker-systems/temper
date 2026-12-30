import net from "node:net";
import { inspect } from "node:util";
import { context, propagation, trace } from "@opentelemetry/api";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { type Collector, installRequestContext, startCollector } from "./helpers/otlp.js";

const OTEL_VARIABLES = [
  "OTEL_EXPORTER_OTLP_ENDPOINT",
  "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
  "OTEL_EXPORTER_OTLP_HEADERS",
  "OTEL_SDK_DISABLED",
  "OTEL_SERVICE_NAME",
];

const request = (init?: RequestInit) => new Request("https://as.test/oauth/jwks", init);

describe("sign-in request spans", () => {
  let held: Promise<unknown>[];
  let removeContext: () => void;
  let collector: Collector | undefined;
  /** Every address a socket was asked to connect to. */
  let connections: string[];

  /** A fresh copy of the module, as a new function instance loads it. */
  const load = () => import("../src/tracing.js");

  beforeEach(() => {
    vi.resetModules();
    for (const name of OTEL_VARIABLES) {
      vi.stubEnv(name, undefined as unknown as string);
    }
    ({ held, remove: removeContext } = installRequestContext());
    connections = [];
    const connect = net.Socket.prototype.connect;
    vi.spyOn(net.Socket.prototype, "connect").mockImplementation(function (
      this: net.Socket,
      ...args: unknown[]
    ) {
      connections.push(inspect(args[0], { depth: 1 }));
      return Reflect.apply(connect, this, args) as net.Socket;
    });
    vi.spyOn(console, "info").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});
  });

  afterEach(async () => {
    removeContext();
    await collector?.close();
    collector = undefined;
    trace.disable();
    context.disable();
    propagation.disable();
    vi.doUnmock("@tasker-systems/temper-telemetry-ts");
    vi.doUnmock("@vercel/functions");
    vi.unstubAllEnvs();
    vi.restoreAllMocks();
  });

  describe("export is off", () => {
    it.each([
      ["no endpoint", {}],
      ["a blank endpoint", { OTEL_EXPORTER_OTLP_ENDPOINT: "  " }],
      [
        "OTEL_SDK_DISABLED=true",
        { OTEL_EXPORTER_OTLP_ENDPOINT: "http://127.0.0.1:4318", OTEL_SDK_DISABLED: "true" },
      ],
      ["plaintext off loopback", { OTEL_EXPORTER_OTLP_ENDPOINT: "http://192.0.2.1:4318" }],
      ["an endpoint that does not parse", { OTEL_EXPORTER_OTLP_ENDPOINT: "not a url" }],
    ])("%s: nothing is exported and the handler is served as it is", async (_case, env) => {
      for (const [name, value] of Object.entries(env)) {
        vi.stubEnv(name, value);
      }
      const { traceDb, traceRequest, internalTraceHeaders } = await load();
      const answer = new Response("ok");
      const db = vi.fn() as never;
      let seen: unknown[] = [];
      const response = await traceRequest(request(), "/oauth/jwks", async () => {
        seen = [traceDb(db), internalTraceHeaders()];
        return answer;
      });

      expect(response).toBe(answer);
      expect(seen[0]).toBe(db);
      expect(seen[1]).toEqual({});
      expect(held).toEqual([]);
      expect(trace.getTracer("any").startSpan("any").isRecording()).toBe(false);
      await new Promise((resolve) => setTimeout(resolve, 50));
      expect(connections).toEqual([]);
    });

    it("loads no telemetry package when no endpoint is configured", async () => {
      const loaded = vi.fn();
      vi.doMock("@tasker-systems/temper-telemetry-ts", () => {
        loaded();
        return {};
      });
      const { traceRequest } = await load();
      await traceRequest(request(), "/oauth/jwks", async () => new Response("ok"));
      expect(loaded).not.toHaveBeenCalled();
    });
  });

  describe("export is on", () => {
    async function on(answer?: number | "never") {
      collector = await startCollector(answer);
      vi.stubEnv("OTEL_EXPORTER_OTLP_ENDPOINT", collector.endpoint);
      return load();
    }

    it("delivers the span after the response, held by waitUntil", async () => {
      const { traceRequest } = await on();
      const answer = new Response("ok");
      const response = await traceRequest(request(), "/oauth/jwks", async () => answer);

      expect(response).toBe(answer);
      expect(collector?.spans()).toEqual([]);
      expect(held).toHaveLength(1);
      await held[0];
      expect(connections).toHaveLength(1);
      expect(collector?.spans()).toMatchObject([
        {
          name: "GET /oauth/jwks",
          kind: 2,
          status: 0,
          service: "temper-sign-in",
          attributes: { method: "GET", "http.route": "/oauth/jwks", status: 200, outcome: "ok" },
        },
      ]);
    });

    it("counts the loading of the telemetry packages in an instance's first request", async () => {
      const real = await vi.importActual<object>("@tasker-systems/temper-telemetry-ts");
      vi.doMock("@tasker-systems/temper-telemetry-ts", async () => {
        await new Promise((resolve) => setTimeout(resolve, 60));
        return { ...real };
      });
      const { traceRequest } = await on();
      await traceRequest(request(), "/oauth/jwks", async () => new Response("ok"));
      await Promise.all(held);
      const [span] = collector?.spans() ?? [];
      expect(span?.attributes.latency_ms).toBeGreaterThanOrEqual(50);
      expect((span?.end ?? 0) - (span?.start ?? 0)).toBeGreaterThanOrEqual(50);
    });

    it("takes the service name from OTEL_SERVICE_NAME when it is set", async () => {
      vi.stubEnv("OTEL_SERVICE_NAME", "chosen-by-operator");
      const { traceRequest } = await on();
      await traceRequest(request(), "/oauth/jwks", async () => new Response("ok"));
      await Promise.all(held);
      expect(collector?.spans()[0]?.service).toBe("chosen-by-operator");
    });

    it("passes a thrown error on unchanged, and records none of its text", async () => {
      const { traceRequest } = await on();
      const thrown = new Error("SECRET-IN-MESSAGE");
      const handle = vi.fn(async () => {
        throw thrown;
      });
      await expect(traceRequest(request(), "/oauth/jwks", handle)).rejects.toBe(thrown);
      expect(handle).toHaveBeenCalledTimes(1);
      await Promise.all(held);
      expect(collector?.spans()).toMatchObject([
        {
          status: 2,
          statusMessage: "",
          events: 0,
          attributes: { status: 500, outcome: "failed", error_code: "unhandled" },
        },
      ]);
      expect(Buffer.concat(collector?.bodies ?? []).includes("SECRET-IN-MESSAGE")).toBe(false);
    });

    it("records a caller's trace ids and does not join its trace", async () => {
      const { traceRequest } = await on();
      const traceId = "0af7651916cd43dd8448eb211c80319c";
      await traceRequest(
        request({
          headers: { traceparent: `00-${traceId}-b7ad6b7169203331-00`, tracestate: "v=SECRET" },
        }),
        "/oauth/jwks",
        async () => new Response("ok"),
      );
      await Promise.all(held);
      const [span] = collector?.spans() ?? [];
      expect(span?.traceId).not.toBe(traceId);
      expect(span?.parentSpanId).toBe("");
      expect(span?.attributes).toMatchObject({
        trace_id: traceId,
        parent_span_id: "b7ad6b7169203331",
        trace_sampled: false,
      });
      expect(Buffer.concat(collector?.bodies ?? []).includes("SECRET")).toBe(false);
    });

    it.each([
      ["the longest a client id may be", "c".repeat(128), true],
      ["longer than a client id may be", "c".repeat(129), false],
      ["a space", "client one", false],
      ["a line break", "client\n1", false],
      ["a letter outside ASCII", "cli\u00e9nt", false],
    ])("records a proven client id only in the form of one: %s", async (_case, id, recorded) => {
      const { noteClient, traceRequest } = await on();
      const req = request();
      await traceRequest(req, "/oauth/token", async () => {
        noteClient(req, id, true);
        return new Response("ok");
      });
      await Promise.all(held);
      expect(collector?.spans()[0]?.attributes.client_id).toBe(recorded ? id : undefined);
    });

    it("names a statement's span only from a tagged template", async () => {
      const { traceDb, traceRequest } = await on();
      const text = "SELECT 1 FROM kb_oauth_flow";
      await traceRequest(request(), "/oauth/token", async () => {
        const db = traceDb((async () => []) as never) as unknown as (text: unknown) => unknown;
        await db(Object.assign([text], { raw: [text] }));
        await db(text);
        await db([text]);
        await db({ text });
        return new Response("ok");
      });
      await Promise.all(held);
      const statements = (collector?.spans() ?? []).filter((span) => span.kind === 3);
      const unread = { name: "postgresql", attributes: { "db.system.name": "postgresql" } };
      expect(statements.map(({ name, attributes }) => ({ name, attributes }))).toEqual([
        {
          name: "SELECT kb_oauth_flow",
          attributes: {
            "db.system.name": "postgresql",
            "db.operation.name": "SELECT",
            "db.collection.name": "kb_oauth_flow",
          },
        },
        unread,
        unread,
        unread,
      ]);
    });

    it("a store that fails is still a failure beside text it refused, in one request or in two", async () => {
      const { failedWith, traceDb, traceRequest } = await on();
      const serve = (codes: string[], answer: "temporarily_unavailable" | "misconfigured") =>
        traceRequest(request(), "/oauth/token", async () => {
          for (const code of codes) {
            const db = traceDb((async () => {
              throw Object.assign(new Error("statement"), { code });
            }) as never);
            await db`SELECT 1 FROM kb_oauth_flow`.catch(() => {});
          }
          return failedWith(answer, new Response(null, { status: 503 }));
        });
      await Promise.all([
        serve(["57P01"], "temporarily_unavailable"),
        serve(["22021"], "temporarily_unavailable"),
        serve(["22021", "57P01"], "temporarily_unavailable"),
        serve(["57P01", "22021"], "temporarily_unavailable"),
        serve(["22021"], "misconfigured"),
      ]);
      await Promise.all(held);
      const roots = (collector?.spans() ?? []).filter((span) => span.kind === 2);
      expect(roots.map((root) => root.attributes.error_code).sort()).toEqual([
        "invalid_request",
        "misconfigured",
        "temporarily_unavailable",
        "temporarily_unavailable",
        "temporarily_unavailable",
      ]);
    });

    it("records a method outside the known set as _OTHER", async () => {
      const { traceRequest } = await on();
      await traceRequest(
        request({ method: "SECRETVERB" }),
        "/oauth/jwks",
        async () => new Response(null, { status: 405 }),
      );
      await Promise.all(held);
      expect(collector?.spans()).toMatchObject([
        {
          name: "_OTHER /oauth/jwks",
          attributes: { method: "_OTHER", outcome: "refused", error_code: "method_not_allowed" },
        },
      ]);
    });

    it("delivers a call the handler stopped waiting for", async () => {
      const { traceCall, traceRequest } = await on();
      await traceRequest(request(), "/oauth/logout", async () => {
        void traceCall(
          "oidc discovery",
          () => new Promise((resolve) => setTimeout(resolve, 100)),
          () => "unavailable",
        );
        return new Response("ok");
      });
      await Promise.all(held);
      const spans = collector?.spans() ?? [];
      const root = spans.find((span) => span.kind === 2);
      expect(spans.find((span) => span.name === "oidc discovery")?.parentSpanId).toBe(root?.spanId);
    });

    it("keeps concurrent requests' spans apart", async () => {
      const { traceCall, traceRequest } = await on();
      const serve = (route: "/oauth/token" | "/oauth/logout", ms: number) =>
        traceRequest(request(), route, async () => {
          await new Promise((resolve) => setTimeout(resolve, ms));
          await traceCall(
            "oidc keys",
            async () => {},
            () => "unavailable",
          );
          return new Response("ok");
        });
      await Promise.all([serve("/oauth/token", 20), serve("/oauth/logout", 5)]);
      await Promise.all(held);
      const spans = collector?.spans() ?? [];
      const roots = spans.filter((span) => span.kind === 2);
      expect(roots).toHaveLength(2);
      expect(new Set(roots.map((root) => root.traceId)).size).toBe(2);
      for (const root of roots) {
        expect(spans.filter((span) => span.parentSpanId === root.spanId)).toHaveLength(1);
      }
    });

    it.each([
      ["refuses", 401],
      ["fails", 500],
      ["does not answer", "never"],
    ] as const)(
      "a backend that %s changes no response, and holds the function a bounded time",
      async (_case, answer) => {
        const { FLUSH_LIMIT_MS, traceRequest } = await on(answer);
        const expected = new Response("ok");
        const started = performance.now();
        const response = await traceRequest(request(), "/oauth/jwks", async () => expected);
        expect(response).toBe(expected);
        expect(performance.now() - started).toBeLessThan(1_000);
        await Promise.all(held);
        expect(performance.now() - started).toBeLessThan(FLUSH_LIMIT_MS + 1_000);
        expect(collector?.bodies.length).toBeGreaterThan(0);
      },
      15_000,
    );

    it("a backend that is down changes no response", async () => {
      const { traceRequest, FLUSH_LIMIT_MS } = await on();
      await collector?.close();
      collector = undefined;
      const expected = new Response("ok");
      const started = performance.now();
      expect(await traceRequest(request(), "/oauth/jwks", async () => expected)).toBe(expected);
      await Promise.all(held);
      expect(performance.now() - started).toBeLessThan(FLUSH_LIMIT_MS + 1_000);
      expect(connections.length).toBeGreaterThan(0);
    }, 15_000);

    it("a telemetry package that cannot be loaded changes no response", async () => {
      vi.doMock("@vercel/functions", () => {
        throw new Error("not installed");
      });
      const { traceRequest } = await on();
      const expected = new Response("ok");
      const handle = vi.fn(async () => expected);
      expect(await traceRequest(request(), "/oauth/jwks", handle)).toBe(expected);
      expect(handle).toHaveBeenCalledTimes(1);
    });

    it("a platform whose waitUntil throws changes no response", async () => {
      const { traceRequest } = await on();
      removeContext();
      ({ remove: removeContext } = installRequestContext(() => {
        throw new Error("no request context");
      }));
      const expected = new Response("ok");
      expect(await traceRequest(request(), "/oauth/jwks", async () => expected)).toBe(expected);
    });

    it.each(["getTracer", "forceFlush", "extractContext"])(
      "a telemetry %s that throws changes no response",
      async (broken) => {
        const real = await vi.importActual<object>("@tasker-systems/temper-telemetry-ts");
        vi.doMock("@tasker-systems/temper-telemetry-ts", () => ({
          ...real,
          [broken]: () => {
            throw new Error("broken");
          },
        }));
        const { traceDb, traceRequest } = await on();
        const expected = new Response("ok");
        const handle = vi.fn(async () => {
          const db = traceDb((async () => ["row"]) as never) as unknown as (
            text: TemplateStringsArray,
          ) => Promise<string[]>;
          expect(await db`SELECT 1 FROM kb_oauth_flow`).toEqual(["row"]);
          return expected;
        });
        expect(await traceRequest(request(), "/oauth/jwks", handle)).toBe(expected);
        expect(handle).toHaveBeenCalledTimes(1);
        await Promise.all(held);
      },
    );
  });
});
