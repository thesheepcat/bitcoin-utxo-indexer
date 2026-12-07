// The browser's view of the data. Two plain fetches against the endpoints
// server/api.ts mounts. Swapping the Vite middleware for PostgREST later means
// changing the two URLs here and nothing else.

import type { Fetched, Snapshot, YearRow } from "../shared/types";

async function request<T>(path: string): Promise<Fetched<T>> {
  let res: Response;
  try {
    res = await fetch(path);
  } catch (err) {
    // A network-level failure: the Vite server itself is gone.
    const message = err instanceof Error ? err.message : String(err);
    return { state: "error", message };
  }

  let body: unknown;
  try {
    body = await res.json();
  } catch {
    return {
      state: "error",
      message: `${path}: response was not JSON (HTTP ${res.status})`,
    };
  }

  // The endpoints answer with a discriminated union on success and failure
  // alike, so the shape is the same either way.
  return body as Fetched<T>;
}

/**
 * Concurrent requests for the same path share one response.
 *
 * The year-stats query is a ~20 GB sequential scan that takes tens of seconds,
 * and two things would otherwise fire it twice: React's StrictMode
 * double-invokes effects in development, and the Refresh button can be clicked
 * again while a scan is already running.
 */
const inFlight = new Map<string, Promise<Fetched<unknown>>>();

function getJson<T>(path: string): Promise<Fetched<T>> {
  const existing = inFlight.get(path);
  if (existing) return existing as Promise<Fetched<T>>;

  const pending = request<T>(path);
  inFlight.set(path, pending as Promise<Fetched<unknown>>);
  void pending.then(
    () => inFlight.delete(path),
    () => inFlight.delete(path),
  );
  return pending;
}

export const fetchSnapshot = (): Promise<Fetched<Snapshot>> =>
  getJson<Snapshot>("/api/snapshot");

export const fetchYearStats = (): Promise<Fetched<YearRow[]>> =>
  getJson<YearRow[]>("/api/year-stats");
