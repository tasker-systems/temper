import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";

/** A span as the collector received it. */
export interface ExportedSpan {
  traceId: string;
  spanId: string;
  parentSpanId: string;
  name: string;
  /** When it began and ended, in milliseconds since the Unix epoch. */
  start: number;
  end: number;
  /** OTLP span kind: 2 is server, 3 is client. */
  kind: number;
  /** OTLP status code: 0 is unset, 2 is error. */
  status: number;
  statusMessage: string;
  attributes: Record<string, unknown>;
  events: number;
  links: number;
  service: unknown;
}

type Field = { number: number; value: bigint | Buffer };

/** The fields of one protobuf message. Enough of the wire format to read OTLP. */
function fields(message: Buffer): Field[] {
  const found: Field[] = [];
  let at = 0;
  const varint = (): bigint => {
    let value = 0n;
    for (let shift = 0n; ; shift += 7n) {
      const byte = message[at++] as number;
      value |= BigInt(byte & 0x7f) << shift;
      if (byte < 0x80) {
        return value;
      }
    }
  };
  const bytes = (length: number): Buffer => {
    at += length;
    return message.subarray(at - length, at);
  };
  while (at < message.length) {
    const tag = varint();
    const wire = Number(tag & 7n);
    const value = wire === 0 ? varint() : bytes(wire === 2 ? Number(varint()) : wire === 1 ? 8 : 4);
    found.push({ number: Number(tag >> 3n), value });
  }
  return found;
}

const all = (message: Buffer, number: number): Buffer[] =>
  fields(message)
    .filter((f) => f.number === number)
    .map((f) => f.value as Buffer);
const text = (message: Buffer, number: number): string =>
  all(message, number)[0]?.toString("utf8") ?? "";
const hex = (message: Buffer, number: number): string =>
  all(message, number)[0]?.toString("hex") ?? "";
const int = (message: Buffer, number: number): number =>
  Number(fields(message).find((f) => f.number === number)?.value ?? 0);

const millis = (message: Buffer, number: number): number =>
  Number((all(message, number)[0] as Buffer).readBigUInt64LE() / 1_000_000n);

function anyValue(message: Buffer): unknown {
  const [field] = fields(message);
  switch (field?.number) {
    case 1:
      return (field.value as Buffer).toString("utf8");
    case 2:
      return field.value === 1n;
    case 3:
      return Number(field.value);
    default:
      return field;
  }
}

const attributes = (message: Buffer, number: number): Record<string, unknown> =>
  Object.fromEntries(
    all(message, number).map((kv) => [text(kv, 1), anyValue(all(kv, 2)[0] as Buffer)]),
  );

/** The spans in one OTLP/protobuf trace export. */
function decode(body: Buffer): ExportedSpan[] {
  return all(body, 1).flatMap((resourceSpans) => {
    const resource = all(resourceSpans, 1)[0] ?? Buffer.alloc(0);
    const service = attributes(resource, 1)["service.name"];
    return all(resourceSpans, 2).flatMap((scopeSpans) =>
      all(scopeSpans, 2).map((span) => {
        const status = all(span, 15)[0] ?? Buffer.alloc(0);
        return {
          traceId: hex(span, 1),
          spanId: hex(span, 2),
          parentSpanId: hex(span, 4),
          name: text(span, 5),
          kind: int(span, 6),
          start: millis(span, 7),
          end: millis(span, 8),
          status: int(status, 3),
          statusMessage: text(status, 2),
          attributes: attributes(span, 9),
          events: all(span, 11).length,
          links: all(span, 13).length,
          service,
        };
      }),
    );
  });
}

export interface Collector {
  /** What `OTEL_EXPORTER_OTLP_ENDPOINT` is set to. */
  endpoint: string;
  /** Every request body received, as sent. */
  bodies: Buffer[];
  spans(): ExportedSpan[];
  clear(): void;
  close(): Promise<void>;
}

/**
 * An OTLP collector on loopback. `answer` is the status it gives, or `"never"` to take the request
 * and not respond.
 */
export async function startCollector(answer: number | "never" = 200): Promise<Collector> {
  const bodies: Buffer[] = [];
  const server: Server = createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on("data", (chunk: Buffer) => chunks.push(chunk));
    req.on("end", () => {
      bodies.push(Buffer.concat(chunks));
      if (answer !== "never") {
        res.writeHead(answer).end();
      }
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  return {
    endpoint: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    bodies,
    spans: () => bodies.flatMap(decode),
    clear: () => {
      bodies.length = 0;
    },
    close: () =>
      new Promise((resolve) => {
        server.close(() => resolve());
        server.closeAllConnections();
      }),
  };
}

const REQUEST_CONTEXT = Symbol.for("@vercel/request-context");

/** Stands in for the platform's request context, whose `waitUntil` holds a function open. */
export function installRequestContext(waitUntil?: () => never): {
  held: Promise<unknown>[];
  remove(): void;
} {
  const held: Promise<unknown>[] = [];
  const hold = (promise: Promise<unknown>) => held.push(promise);
  const globals = globalThis as Record<symbol, unknown>;
  globals[REQUEST_CONTEXT] = { get: () => ({ waitUntil: waitUntil ?? hold }) };
  return {
    held,
    remove: () => {
      delete globals[REQUEST_CONTEXT];
    },
  };
}
