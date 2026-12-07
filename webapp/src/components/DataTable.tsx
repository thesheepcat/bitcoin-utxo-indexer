// The table view that every chart in this app ships with. It is not a fallback:
// it is the WCAG-clean equivalent of the plot, it is what satisfies the
// contrast relief rule on the light-mode orange series, and it is where exact
// values live so the tooltip never gates a number.

import { full, percent } from "../format";
import type { Point } from "./YearBarChart";

type Props = {
  points: Point[];
  dataKey: "utxoCount" | "btc";
  /** Column heading for the measure, e.g. "UTXOs" or "BTC". */
  measureHeader: string;
  caption: string;
};

export function DataTable({ points, dataKey, measureHeader, caption }: Props) {
  const total = points.reduce((sum, p) => sum + p[dataKey], 0);

  return (
    <div className="table-wrap">
      <table className="data">
        <caption className="sr-only" style={{ position: "absolute", left: -9999 }}>
          {caption}
        </caption>
        <thead>
          <tr>
            <th scope="col">Year</th>
            <th scope="col">{measureHeader}</th>
            <th scope="col">Share</th>
          </tr>
        </thead>
        <tbody>
          {points.map((p) => (
            <tr key={p.year}>
              <th scope="row" style={{ fontWeight: 400 }}>
                {p.year}
              </th>
              <td>{full(p[dataKey])}</td>
              <td>{total > 0 ? percent(p[dataKey] / total) : "--"}</td>
            </tr>
          ))}
        </tbody>
        <tfoot>
          <tr>
            <td>Total</td>
            <td>{full(total)}</td>
            <td>{total > 0 ? percent(1) : "--"}</td>
          </tr>
        </tfoot>
      </table>
    </div>
  );
}
