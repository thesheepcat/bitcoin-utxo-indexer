// The contract between the Vite server middleware and the React app. Imported
// by both so the two cannot drift apart; contains no runtime code, so nothing
// here drags a server dependency into the browser bundle.

export type YearRow = {
  /** Calendar year (UTC) of the block that created the still-unspent output. */
  year: number;
  /** Outputs created that year that are still unspent at snapshot time. */
  utxoCount: number;
  /** Their combined value, in satoshis. */
  totalSats: number;
};

export type Snapshot = {
  snapshotTakenAt: string;
  blockHeight: number;
  blockHash: string;
  blockTime: string;
  utxoCount: number;
  totalSats: number;
  loadFinishedAt: string;
  bitcoindVersion: string;
};

/** The schema exists but no snapshot has been loaded into it yet. */
export type Empty = { state: "empty" };
export type Loaded<T> = { state: "loaded"; data: T };
/** Only ever produced by the HTTP layer, never by the database layer. */
export type Failed = { state: "error"; message: string };

export type Result<T> = Empty | Loaded<T>;
export type Fetched<T> = Result<T> | Failed;
