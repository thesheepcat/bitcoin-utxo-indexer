import { useCallback, useEffect, useState } from "react";
import type { Fetched, Snapshot, YearRow } from "../shared/types";
import { fetchSnapshot, fetchYearStats } from "./api";
import { toBtc } from "./format";
import { useElapsed } from "./useElapsed";
import { ChartCard } from "./components/ChartCard";
import { DataTable } from "./components/DataTable";
import { SnapshotBar } from "./components/SnapshotBar";
import { YearBarChart, type Point } from "./components/YearBarChart";

type Theme = "system" | "light" | "dark";

export function App() {
  const [theme, setTheme] = useState<Theme>("system");
  const [snapshot, setSnapshot] = useState<Fetched<Snapshot> | null>(null);
  const [years, setYears] = useState<Fetched<YearRow[]> | null>(null);
  const [busy, setBusy] = useState(true);
  const elapsed = useElapsed(busy);

  useEffect(() => {
    const root = document.documentElement;
    if (theme === "system") root.removeAttribute("data-theme");
    else root.setAttribute("data-theme", theme);
  }, [theme]);

  const load = useCallback(() => {
    setBusy(true);
    // Fired separately rather than with Promise.all: the snapshot row comes
    // back in milliseconds and should not wait behind the year scan.
    void fetchSnapshot().then(setSnapshot);
    void fetchYearStats().then((result) => {
      setYears(result);
      setBusy(false);
    });
  }, []);

  useEffect(() => {
    load();
  }, [load]);

  // Previous points survive a refetch, so the charts hold their frame at
  // reduced opacity instead of flashing a skeleton.
  const points: Point[] | null =
    years?.state === "loaded"
      ? years.data.map((r) => ({
          year: r.year,
          utxoCount: r.utxoCount,
          btc: toBtc(r.totalSats),
        }))
      : null;

  return (
    <div className="viz-root">
      <div className="shell">
        <header className="page-head">
          <div>
            <h1 className="page-title">UTXO set by creation year</h1>
            <p className="page-sub">
              Every unspent output in the latest snapshot, grouped by the year of
              the block that created it.
            </p>
          </div>
          <div style={{ display: "flex", gap: 8, flex: "none" }}>
            <div className="toggle" role="group" aria-label="Colour theme">
              {(["system", "light", "dark"] as const).map((t) => (
                <button
                  key={t}
                  type="button"
                  aria-pressed={theme === t}
                  onClick={() => setTheme(t)}
                >
                  {t[0]!.toUpperCase() + t.slice(1)}
                </button>
              ))}
            </div>
            <div className="toggle">
              <button type="button" onClick={load} disabled={busy}>
                {busy ? "Loading..." : "Refresh"}
              </button>
            </div>
          </div>
        </header>

        {snapshot?.state === "loaded" ? <SnapshotBar snapshot={snapshot.data} /> : null}

        {points === null ? (
          <Placeholder years={years} elapsed={elapsed} />
        ) : (
          <>
            <ChartCard
              title="Unspent outputs by creation year"
              subtitle="How many outputs created in each year have still not been spent. This is the age profile of the current UTXO set, not a count of outputs created that year -- everything spent since has been removed."
              chart={
                <YearBarChart
                  points={points}
                  dataKey="utxoCount"
                  color="var(--series-1)"
                  hoverColor="var(--series-1-hover)"
                  unit="UTXOs"
                  ariaLabel="Bar chart of unspent output count by creation year"
                  stale={busy}
                />
              }
              table={
                <DataTable
                  points={points}
                  dataKey="utxoCount"
                  measureHeader="UTXOs"
                  caption="Unspent output count by creation year"
                />
              }
            />

            <ChartCard
              title="Bitcoin held by creation year"
              subtitle="The combined value of those same outputs, in BTC -- effectively how much of the supply last moved in each year. Coins that have never been spent since being mined sit in their mining year."
              chart={
                <YearBarChart
                  points={points}
                  dataKey="btc"
                  color="var(--series-2)"
                  hoverColor="var(--series-2-hover)"
                  unit="BTC"
                  ariaLabel="Bar chart of bitcoin held by creation year"
                  stale={busy}
                />
              }
              table={
                <DataTable
                  points={points}
                  dataKey="btc"
                  measureHeader="BTC"
                  caption="Bitcoin held by creation year"
                />
              }
            />
          </>
        )}
      </div>
    </div>
  );
}

function Placeholder({
  years,
  elapsed,
}: {
  years: Fetched<YearRow[]> | null;
  elapsed: number;
}) {
  if (years?.state === "error") {
    return (
      <div className="notice">
        <h2>Could not reach the database</h2>
        <p>
          {years.message}
          <br />
          <br />
          Check <code>UTXOSET_DB_HOST</code> in <code>.env</code>, and that the{" "}
          <code>utxoset-postgres</code> container is running on that machine.
        </p>
      </div>
    );
  }

  if (years?.state === "empty") {
    return (
      <div className="notice">
        <h2>No snapshot loaded yet</h2>
        <p>
          The database exists but <code>utxoset.utxos</code> has no data, so there
          is nothing to chart. Run <code>utxoset-snapshot run</code> once the node
          has finished syncing, then refresh this page.
        </p>
      </div>
    );
  }

  return (
    <div className="notice">
      <h2>Scanning the UTXO set</h2>
      <p>
        The two charts come from one <code>GROUP BY</code> over the whole of{" "}
        <code>utxoset.utxos</code>, with no aggregate table or covering index
        behind it -- so this is a full sequential scan of roughly 20 GB and takes
        tens of seconds.
        <br />
        <br />
        <span className="elapsed">{elapsed}s</span> elapsed
      </p>
    </div>
  );
}
