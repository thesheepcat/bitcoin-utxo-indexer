// One bar chart per measure. Both charts in this app are the same form -- a
// single series of magnitudes over an ordered, discrete axis -- so they share
// this component and differ only in data key, colour and units.
//
// Deliberately NOT a dual-axis chart. UTXO count and BTC amount share an
// x-axis but differ by orders of magnitude, so putting them on one plot with
// two y-scales would let an arbitrary choice of scales imply a correlation that
// is not in the data. Two charts, one measure each.

import {
  Bar,
  BarChart,
  CartesianGrid,
  LabelList,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";
import { compact, full, niceAxis } from "../format";

export type Point = {
  year: number;
  utxoCount: number;
  /** Already converted from satoshis, so the axis needs no further maths. */
  btc: number;
};

type Props = {
  points: Point[];
  dataKey: "utxoCount" | "btc";
  /** A CSS custom property reference, so dark mode needs no JS. */
  color: string;
  hoverColor: string;
  /** Singular unit shown beside the value in the tooltip, e.g. "BTC". */
  unit: string;
  /** Accessible description of the whole plot. */
  ariaLabel: string;
  stale: boolean;
};

/* Recharts' render-prop payloads are generically typed; these narrow shapes are
   the fields actually used, cast once here rather than at each use. */
type TooltipArg = {
  active?: boolean | undefined;
  payload?: ReadonlyArray<{ payload?: Point | undefined }> | undefined;
};

type LabelArg = {
  x?: number | string | undefined;
  y?: number | string | undefined;
  width?: number | string | undefined;
  value?: number | string | undefined;
  index?: number | undefined;
};

const num = (v: number | string | undefined): number =>
  typeof v === "number" ? v : Number(v ?? 0);

export function YearBarChart({
  points,
  dataKey,
  color,
  hoverColor,
  unit,
  ariaLabel,
  stale,
}: Props) {
  const values = points.map((p) => p[dataKey]);
  const max = values.length > 0 ? Math.max(...values) : 0;
  // The peak is the one bar that gets a direct label. Labelling every bar is
  // noise and goes unread; the axis and the tooltip carry the rest.
  const peakIndex = values.indexOf(max);
  // A clean ceiling with round ticks, which also leaves the peak's cap label
  // room to sit above the bar instead of being clipped by the plot area.
  const axis = niceAxis(max);

  return (
    <div className="plot" data-stale={stale} role="group" aria-label={ariaLabel}>
      <ResponsiveContainer width="100%" height={300}>
        <BarChart
          data={points}
          margin={{ top: 20, right: 8, bottom: 4, left: 0 }}
          barCategoryGap="18%"
          accessibilityLayer
        >
          {/* Horizontal only, hairline, solid -- dashed gridlines read as a
              threshold or a projection when they are just a grid. */}
          <CartesianGrid vertical={false} stroke="var(--grid)" strokeWidth={1} />
          <XAxis
            dataKey="year"
            tickLine={false}
            axisLine={{ stroke: "var(--baseline)", strokeWidth: 1 }}
            tick={{ fill: "var(--text-secondary)", fontSize: 12 }}
            /* Drops labels rather than letting 18 years collide on a narrow
               screen. */
            interval="equidistantPreserveStart"
            minTickGap={8}
          />
          <YAxis
            tickLine={false}
            axisLine={false}
            tick={{ fill: "var(--text-secondary)", fontSize: 12 }}
            tickFormatter={compact}
            domain={[0, axis.max]}
            ticks={axis.ticks}
            width={52}
          />
          <Tooltip
            /* The bar itself is the hit target; the default cursor rectangle is
               a large block of ink doing nothing. */
            cursor={false}
            content={(raw) => {
              const { active, payload } = raw as TooltipArg;
              const point = payload?.[0]?.payload;
              if (!active || !point) return null;
              return (
                <div className="tip">
                  <div className="tip-year">{point.year}</div>
                  <div className="tip-row">
                    <span className="tip-key" style={{ background: color }} />
                    <span className="tip-value">{full(point[dataKey])}</span>
                    <span className="tip-unit">{unit}</span>
                  </div>
                </div>
              );
            }}
          />
          <Bar
            dataKey={dataKey}
            fill={color}
            /* Cap the thickness and let the band's leftover be air. */
            maxBarSize={24}
            /* Rounded data-end, square at the baseline. */
            radius={[4, 4, 0, 0]}
            activeBar={{ fill: hoverColor }}
            isAnimationActive={false}
          >
            <LabelList
              dataKey={dataKey}
              content={(raw) => {
                const { x, y, width, value, index } = raw as LabelArg;
                if (index !== peakIndex) return null;
                return (
                  <text
                    x={num(x) + num(width) / 2}
                    y={num(y) - 7}
                    textAnchor="middle"
                    fill="var(--text-primary)"
                    fontSize={12}
                    fontWeight={600}
                  >
                    {compact(num(value))}
                  </text>
                );
              }}
            />
          </Bar>
        </BarChart>
      </ResponsiveContainer>
    </div>
  );
}
