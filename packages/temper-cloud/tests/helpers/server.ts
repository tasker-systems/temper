import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { vi } from "vitest";

export type Answer = (req: IncomingMessage, body: string, res: ServerResponse) => unknown;

export interface LocalServer {
  origin: string;
  /** The requests received, in order. */
  requests: { method: string; url: string; headers: IncomingMessage["headers"]; body: string }[];
  /** What answers from now on. */
  answer: Answer;
  /** How many connections are open. */
  connections(): Promise<number>;
  close(): Promise<void>;
}

/** An HTTP server on loopback, answering as `answer` says. */
export async function startServer(answer: Answer): Promise<LocalServer> {
  const server = createServer((req, res) => {
    const chunks: Buffer[] = [];
    req.on("data", (chunk: Buffer) => chunks.push(chunk));
    req.on("end", () => {
      const body = Buffer.concat(chunks).toString("utf8");
      const { method = "", url = "", headers } = req;
      local.requests.push({ method, url, headers, body });
      void local.answer(req, body, res);
    });
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const local: LocalServer = {
    origin: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    requests: [],
    answer,
    connections: () =>
      new Promise((resolve, reject) =>
        server.getConnections((err, count) => (err ? reject(err) : resolve(count))),
      ),
    close: () =>
      new Promise((resolve) => {
        server.close(() => resolve());
        server.closeAllConnections();
      }),
  };
  return local;
}

/** Takes the request and never answers. */
export const hang: Answer = () => {};

/** Answers 200 and the start of a body, and never the rest. */
export const stall: Answer = (_req, _body, res) => {
  res.writeHead(200, { "content-type": "application/json" });
  res.write("{");
};

export const redirectTo =
  (location: string): Answer =>
  (_req, _body, res) => {
    res.writeHead(307, { location }).end();
  };

/** Runs every `AbortSignal.timeout` at a `factor`th of its length, and answers what was asked for. */
export function shortenLimits(factor: number): number[] {
  const asked: number[] = [];
  const timeout = AbortSignal.timeout.bind(AbortSignal);
  vi.spyOn(AbortSignal, "timeout").mockImplementation((ms) => {
    asked.push(ms);
    return timeout(ms / factor);
  });
  return asked;
}

export const wait = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
