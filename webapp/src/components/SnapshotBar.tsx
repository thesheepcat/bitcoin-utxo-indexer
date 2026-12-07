// Which snapshot the charts below are showing. Modest stat tiles, not a hero
// figure: the charts are the subject of this view, and a 48px number competing
// with them would misplace the emphasis.

import { compact, formatUtcDate, formatUtcDateTime, full, toBtc } from "../format";
import type { Snapshot } from "../../shared/types";

export function SnapshotBar({ snapshot }: { snapshot: Snapshot }) {
  const tiles: Array<{ label: string; value: string; note?: string }> = [
    {
      label: "Block height",
      value: full(snapshot.blockHeight),
      note: formatUtcDate(snapshot.blockTime),
    },
    {
      label: "Unspent outputs",
      value: compact(snapshot.utxoCount),
      note: `${full(snapshot.utxoCount)} exactly`,
    },
    {
      label: "Total value",
      value: `${compact(toBtc(snapshot.totalSats))} BTC`,
      note: `${full(toBtc(snapshot.totalSats))} BTC`,
    },
    {
      label: "Snapshot taken",
      value: formatUtcDate(snapshot.snapshotTakenAt),
      note: formatUtcDateTime(snapshot.loadFinishedAt).replace(/^/, "loaded "),
    },
    {
      label: "Node",
      value: snapshot.bitcoindVersion.replace(/^\/|\/$/g, "").replace("Satoshi:", ""),
      note: "bitcoind subversion",
    },
  ];

  return (
    <div className="stat-row">
      {tiles.map((t) => (
        <div className="stat" key={t.label}>
          <span className="stat-label">{t.label}</span>
          <span className="stat-value">{t.value}</span>
          {t.note ? <span className="stat-note">{t.note}</span> : null}
        </div>
      ))}
    </div>
  );
}
