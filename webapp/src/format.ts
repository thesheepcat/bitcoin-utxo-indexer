// Number and date formatting. Kept in one place so the axis, the direct label,
// the tooltip and the table all round identically -- a value that reads 2.4M on
// the axis and 2.37M in the tooltip looks like a bug.

const COMPACT = new Intl.NumberFormat("en-US", {
  notation: "compact",
  maximumFractionDigits: 1,
});

const FULL = new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 });

const PERCENT = new Intl.NumberFormat("en-US", {
  style: "percent",
  minimumFractionDigits: 1,
  maximumFractionDigits: 1,
});

/** Axis ticks and direct labels: 0 / 10M / 20M. */
export const compact = (n: number): string => COMPACT.format(n);

/** Tooltips and table cells: the exact number, grouped. */
export const full = (n: number): string => FULL.format(n);

export const percent = (fraction: number): string => PERCENT.format(fraction);

export const SATS_PER_BTC = 100_000_000;

/** Satoshis to whole BTC. The charts and tables are all denominated in BTC. */
export const toBtc = (sats: number): number => sats / SATS_PER_BTC;

export function formatUtcDate(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toISOString().slice(0, 10);
}

export function formatUtcDateTime(iso: string): string {
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return `${d.toISOString().slice(0, 16).replace("T", " ")} UTC`;
}

/* --- axis scaling -------------------------------------------------------- */

const NICE_MULTIPLES = [1, 2, 2.5, 5, 10];

/** The smallest "clean" number (1, 2, 2.5, 5 or 10 x a power of ten) >= raw. */
function niceStep(raw: number): number {
  if (!(raw > 0)) return 1;
  const magnitude = 10 ** Math.floor(Math.log10(raw));
  for (const m of NICE_MULTIPLES) {
    if (raw <= m * magnitude * (1 + 1e-9)) return m * magnitude;
  }
  return 10 * magnitude;
}

/**
 * An axis ceiling and evenly spaced ticks that all land on round numbers.
 *
 * Letting the domain run to `max * 1.08` leaves room for the peak's direct
 * label but produces ticks like 36.7M / 28.5M / 19M, which are unreadable. This
 * picks whichever of 3, 4 or 5 intervals yields the tightest clean ceiling, so
 * the headroom stays small and every tick is a number worth printing.
 */
export function niceAxis(max: number): { max: number; ticks: number[] } {
  if (!(max > 0)) return { max: 1, ticks: [0, 1] };
  const target = max * 1.02;
  let best = { max: Infinity, ticks: [] as number[] };
  for (const intervals of [3, 4, 5]) {
    const step = niceStep(target / intervals);
    const top = step * intervals;
    if (top < best.max) {
      best = {
        max: top,
        ticks: Array.from({ length: intervals + 1 }, (_, i) => i * step),
      };
    }
  }
  return best;
}
