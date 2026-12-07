// A Vite plugin that serves the two JSON endpoints the charts read.
//
// Why this exists: the browser cannot open a PostgreSQL connection, so
// *something* has to run the SQL in a process that can. Rather than stand up a
// separate service, this mounts a middleware inside the Vite server you are
// already running -- so `npm run dev` is the whole application, with no second
// process to start, supervise or deploy.
//
// If you later want the charts served without Vite, replace this file with
// PostgREST (a container alongside utxoset-postgres) and point src/api.ts at
// it. Nothing in src/ knows how the JSON is produced.

import type { Plugin } from "vite";
import type { IncomingMessage, ServerResponse } from "node:http";
import { createDb, type Db } from "./db.ts";

type Middleware = (
  req: IncomingMessage,
  res: ServerResponse,
  next: (err?: unknown) => void,
) => void;

function sendJson(res: ServerResponse, status: number, body: unknown): void {
  const payload = JSON.stringify(body);
  res.statusCode = status;
  res.setHeader("Content-Type", "application/json; charset=utf-8");
  // The answer changes once a week, but it is cheap to re-ask and stale data
  // on a dashboard is worse than a slow one.
  res.setHeader("Cache-Control", "no-store");
  res.end(payload);
}

function makeHandler(db: Db): Middleware {
  return (req, res, next) => {
    const path = (req.url ?? "").split("?")[0];
    if (path !== "/api/snapshot" && path !== "/api/year-stats") {
      next();
      return;
    }

    const started = Date.now();
    const run = path === "/api/snapshot" ? db.snapshot() : db.yearStats();

    run.then(
      (result) => {
        const ms = Date.now() - started;
        console.log(`[api] ${path} -> ${result.state} in ${ms} ms`);
        sendJson(res, 200, result);
      },
      (err: unknown) => {
        const ms = Date.now() - started;
        const message = err instanceof Error ? err.message : String(err);
        console.error(`[api] ${path} failed after ${ms} ms: ${message}`);
        // The message is the driver's own and can name the host or role, which
        // is exactly what you need to debug a local dashboard.
        sendJson(res, 502, { state: "error", message });
      },
    );
  };
}

export function apiPlugin(env: Record<string, string | undefined>): Plugin {
  const db = createDb(env);
  const handler = makeHandler(db);

  return {
    name: "utxoset-api",
    configureServer(server) {
      server.middlewares.use(handler);
      server.httpServer?.once("close", () => {
        void db.close();
      });
    },
    configurePreviewServer(server) {
      server.middlewares.use(handler);
    },
  };
}
