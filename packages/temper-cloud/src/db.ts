import { type NeonQueryFunction, neon } from "@neondatabase/serverless";
import { traceDb } from "./tracing.js";

export function getDb(): NeonQueryFunction<false, false> {
  const databaseUrl = process.env.DATABASE_URL;
  if (!databaseUrl) {
    throw new Error("DATABASE_URL environment variable is required");
  }
  return traceDb(neon(databaseUrl));
}

export type NeonClient = NeonQueryFunction<false, false>;
