import { useId, useState } from "react";
import type { ReactNode } from "react";

type Props = {
  title: string;
  subtitle: string;
  chart: ReactNode;
  table: ReactNode;
};

/**
 * Title, explanation, and a chart/table switch. A single series needs no
 * legend box -- there is one colour, and the title already says what is
 * plotted -- so the card header carries the identity instead.
 */
export function ChartCard({ title, subtitle, chart, table }: Props) {
  const [view, setView] = useState<"chart" | "table">("chart");
  const titleId = useId();

  return (
    <section className="card" aria-labelledby={titleId}>
      <header className="card-head">
        <div>
          <h2 className="card-title" id={titleId}>
            {title}
          </h2>
          <p className="card-sub">{subtitle}</p>
        </div>
        <div className="toggle" role="group" aria-label={`View ${title} as`}>
          <button
            type="button"
            aria-pressed={view === "chart"}
            onClick={() => setView("chart")}
          >
            Chart
          </button>
          <button
            type="button"
            aria-pressed={view === "table"}
            onClick={() => setView("table")}
          >
            Table
          </button>
        </div>
      </header>
      {view === "chart" ? chart : table}
    </section>
  );
}
