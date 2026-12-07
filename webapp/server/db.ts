// Database access for the Vite server process.
//
// This file is the ONLY place that talks to PostgreSQL, and it never reaches
// the browser bundle. A browser cannot connect to PostgreSQL directly: the
// wire protocol runs over a raw TCP socket, and browser JavaScript has no raw
// sockets. So the queries run here, in Node, and the browser sees plain JSON
// over HTTP.
//
// Everything below is deliberately un-optimised on the database side: no
// aggregate tables, no extra indexes, no materialised views. The two charts are
// served by one `GROUP BY` over the whole of utxoset.utxos, exactly as written.

import { Pool } from "pg";
import type { PoolConfig, DatabaseError } from "pg";

export type { YearRow, Snapshot, Result } from "../shared/types";
import type { YearRow, Snapshot, Result } from "../shared/types";

// --- the two queries, verbatim -------------------------------------------

/**
 * Both charts come from this single query. It returns one row per calendar
 * year, around 18 rows in total.
 *
 * `created_at` is the header time of the block that created the output, and the
 * table holds only outputs that are still unspent. So this is the age
 * distribution of the live UTXO set -- "coins last moved in year N" -- not a
 * count of outputs created in that year.
 *
 * Cost: a full sequential scan of utxoset.utxos (~20 GB). Neither existing
 * index helps, because there is no WHERE clause to narrow and `sum(value_sats)`
 * is not covered by either of them. Expect tens of seconds.
 */
const YEAR_STATS_SQL = `
SELECT extract(year from created_at)::int AS year,
       count(*)                           AS utxo_count,
       sum(value_sats)                    AS total_sats
FROM utxoset.utxos
GROUP BY 1
ORDER BY 1
`;

/** The single row describing which snapshot is currently live. */
const SNAPSHOT_SQL = `
SELECT snapshot_taken_at,
       block_height,
       block_hash,
       block_time,
       utxo_count,
       total_sats,
       load_finished_at,
       bitcoind_version
FROM utxoset.snapshot_info
`;

// --- plumbing ------------------------------------------------------------

/** PostgreSQL error code for "relation does not exist". */
const UNDEFINED_TABLE = "42P01";

function isUndefinedTable(err: unknown): boolean {
  return (err as DatabaseError | undefined)?.code === UNDEFINED_TABLE;
}

/**
 * `count(*)` is a bigint and `sum(bigint)` is a numeric, and node-postgres
 * hands both back as strings rather than silently losing precision. Converting
 * is safe here -- the largest value in play is the total supply, 2.1e15
 * satoshis, well under Number.MAX_SAFE_INTEGER (9.007e15) -- but assert it
 * rather than assume it.
 */
function toSafeInt(value: unknown, field: string): number {
  const n = typeof value === "number" ? value : Number(value);
  if (!Number.isFinite(n)) {
    throw new Error(`${field}: expected a number, got ${JSON.stringify(value)}`);
  }
  if (!Number.isSafeInteger(n)) {
    throw new Error(`${field}: ${n} is outside JS safe-integer range`);
  }
  return n;
}

function toIsoString(value: unknown, field: string): string {
  if (value instanceof Date) return value.toISOString();
  if (typeof value === "string") return value;
  throw new Error(`${field}: expected a timestamp, got ${JSON.stringify(value)}`);
}

export type Db = {
  yearStats(): Promise<Result<YearRow[]>>;
  snapshot(): Promise<Result<Snapshot>>;
  close(): Promise<void>;
};

export function createDb(env: Record<string, string | undefined>): Db {
  const config: PoolConfig = {
    host: env.UTXOSET_DB_HOST ?? "localhost",
    port: Number(env.UTXOSET_DB_PORT ?? 5432),
    database: env.UTXOSET_DB_NAME ?? "utxoset",
    user: env.UTXOSET_DB_USER ?? "utxoset_reader",
    // No password, and no TLS: pg_hba.conf uses `trust` for this role and the
    // container serves no certificate, so `sslmode=require` would fail.
    ssl: false,
    // The reader role is capped at 20 connections and the app issues at most
    // two queries at a time.
    max: 4,
    // utxoset_reader already carries `statement_timeout = 10min` server-side.
    // These are the client-side mirrors, so a dead socket cannot pin a handle
    // for longer than the server would allow the query itself.
    statement_timeout: 600_000,
    query_timeout: 620_000,
    connectionTimeoutMillis: 10_000,
    application_name: "utxoset-webapp",
  };

  const pool = new Pool(config);

  // Without this, a backend dropped while idle takes the whole process down.
  pool.on("error", (err) => {
    console.error("[db] idle client error:", err.message);
  });

  return {
    async yearStats(): Promise<Result<YearRow[]>> {
      try {
        const { rows } = await pool.query(YEAR_STATS_SQL);
        return {
          state: "loaded",
          data: rows.map((r) => ({
            year: toSafeInt(r.year, "year"),
            utxoCount: toSafeInt(r.utxo_count, "utxo_count"),
            totalSats: toSafeInt(r.total_sats, "total_sats"),
          })),
        };
      } catch (err) {
        if (isUndefinedTable(err)) return { state: "empty" };
        throw err;
      }
    },

    async snapshot(): Promise<Result<Snapshot>> {
      try {
        const { rows } = await pool.query(SNAPSHOT_SQL);
        const row = rows[0];
        // snapshot_info is created by `init-db` but stays empty until the
        // first run finishes, so "table exists, no rows" is a normal state.
        if (!row) return { state: "empty" };
        return {
          state: "loaded",
          data: {
            snapshotTakenAt: toIsoString(row.snapshot_taken_at, "snapshot_taken_at"),
            blockHeight: toSafeInt(row.block_height, "block_height"),
            blockHash: String(row.block_hash),
            blockTime: toIsoString(row.block_time, "block_time"),
            utxoCount: toSafeInt(row.utxo_count, "utxo_count"),
            totalSats: toSafeInt(row.total_sats, "total_sats"),
            loadFinishedAt: toIsoString(row.load_finished_at, "load_finished_at"),
            bitcoindVersion: String(row.bitcoind_version),
          },
        };
      } catch (err) {
        if (isUndefinedTable(err)) return { state: "empty" };
        throw err;
      }
    },

    async close() {
      await pool.end();
    },
  };
}
