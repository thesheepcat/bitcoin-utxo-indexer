# utxoset-webapp

A small React + TypeScript dashboard over the `utxoset` database, showing two
charts of the live UTXO set:

1. **Unspent outputs by creation year** — how many outputs created in each year
   are still unspent.
2. **Bitcoin held by creation year** — their combined value, in BTC.

Both are bucketed by `created_at`, the header time of the block that created the
output. Because the table holds only *unspent* outputs, these are the **age
profile of the current UTXO set** — "coins last moved in year N" — not a count
of outputs created that year. Everything spent since has been removed.

## Why there is a server process at all

A browser cannot connect to PostgreSQL. The wire protocol runs over a raw TCP
socket and browser JavaScript has no raw sockets, so no amount of client-side
code can talk to the database directly.

Rather than stand up a separate API service, [`server/api.ts`](server/api.ts)
mounts a middleware **inside the Vite server you are already running**. So
`npm run dev` is the whole application: one process, no second service to start,
supervise or deploy. The browser sees two JSON endpoints; everything that knows
about PostgreSQL lives in [`server/db.ts`](server/db.ts) and never enters the
browser bundle.

## Running it

```bash
cd webapp
npm install          # ~80 packages, no build step for pg
cp .env.example .env # then set UTXOSET_DB_HOST to your database machine
npm run dev          # http://localhost:5173
```

There is no password to configure. `deploy/pg_hba.conf` grants `utxoset_reader`
`trust` from the LAN, and the role is additionally forced read-only
(`default_transaction_read_only = on`) with a 10-minute `statement_timeout`, so
the worst this app can do to the database is run a slow `SELECT`.

If no snapshot has been loaded yet, the page says so rather than erroring: the
`42P01` ("relation does not exist") and empty-`snapshot_info` cases are both
handled as a normal "no data yet" state.

## The query

Both charts come from a single query, in [`server/db.ts`](server/db.ts):

```sql
SELECT extract(year from created_at)::int AS year,
       count(*)                           AS utxo_count,
       sum(value_sats)                    AS total_sats
FROM utxoset.utxos
GROUP BY 1
ORDER BY 1
```

Roughly 18 rows out — but getting them is a **full sequential scan of
`utxoset.utxos`**, around 20 GB. Neither existing index helps: there is no
`WHERE` clause to narrow, and `sum(value_sats)` is not covered by
`utxos_created_at_idx` or `utxos_script_pubkey_idx`. Expect tens of seconds. The
loading state counts up in seconds for exactly this reason.

This is deliberate — no aggregate table, no covering index, no materialised
view. Two ways to change that later:

| Change | Effect | Cost |
|---|---|---|
| Covering index `(created_at, value_sats)` | index-only scan, ~4.5 GB instead of ~20 GB | ~4.5 GB disk, longer P6 |
| 18-row aggregate table built in P6 and moved by the P7 swap | instant, forever | a small change to the Rust job |

Note that a **materialised view is not a drop-in option here**: it registers a
dependency on `utxoset.utxos`, which would make the swap's
`DROP TABLE IF EXISTS utxoset.utxos` fail. A plain table registers no such
dependency.

## Layout

| Path | What it is |
|---|---|
| `shared/types.ts` | the contract between server and client; no runtime code |
| `server/db.ts` | the only file that talks to PostgreSQL — the pool, the two queries, the result parsing |
| `server/api.ts` | the Vite plugin exposing `/api/snapshot` and `/api/year-stats` |
| `src/api.ts` | the browser's two fetches, with in-flight de-duplication |
| `src/components/YearBarChart.tsx` | the bar chart, shared by both measures |
| `src/components/DataTable.tsx` | the table view every chart ships with |
| `src/format.ts` | one place for number formatting and clean axis ticks |

## Chart design notes

A few choices are deliberate and worth not undoing by accident:

- **Two charts, not one with two y-axes.** UTXO count and BTC share an x-axis
  but differ by orders of magnitude; a dual axis would let an arbitrary choice
  of scales imply a correlation that is not in the data.
- **Each chart has a table view.** It is not a fallback — it is what keeps every
  exact value reachable without hovering, and it is what licenses the orange
  series, which sits below 3:1 contrast on the light surface.
- **One colour per chart, not a gradient across the bars.** Bar length already
  encodes the value; colouring by year would double-encode it and spend the only
  free channel on information the chart already shows.
- **Only the peak bar is directly labelled.** A number on every bar goes unread.
- **Dark mode is selected, not inverted.** The dark steps are the same two hues
  re-stepped for the dark surface. Both palettes were checked with the dataviz
  validator: light `#257de0,#f47230` on `#ffffff` and dark `#338ced,#e76624` on
  `#191919`.

## Possible next steps

- A consistency check against `utxoset.snapshot_info`: the sum of the year
  buckets should equal `utxo_count` and `total_sats` exactly. A visible warning
  when they disagree would catch a bad load.
- Breakdown by output type, derived from `script_pubkey` prefix bytes — the
  schema has no `script_type` column, so it has to come from a `CASE`.
- Serving without Vite, by replacing `server/api.ts` with PostgREST in the
  existing compose project. Nothing in `src/` would need to change beyond the
  two URLs.
