import { useEffect, useState } from "react";

/**
 * Seconds since `active` became true, or 0 when it is false.
 *
 * The year-stats scan takes tens of seconds on a cold cache. A spinner with no
 * sense of progress reads as a hang, so the loading state counts up instead.
 */
export function useElapsed(active: boolean): number {
  const [seconds, setSeconds] = useState(0);

  useEffect(() => {
    if (!active) {
      setSeconds(0);
      return;
    }
    const started = Date.now();
    setSeconds(0);
    const id = window.setInterval(() => {
      setSeconds(Math.floor((Date.now() - started) / 1000));
    }, 1000);
    return () => window.clearInterval(id);
  }, [active]);

  return seconds;
}
