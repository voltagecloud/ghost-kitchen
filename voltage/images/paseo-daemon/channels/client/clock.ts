import { useEffect, useState } from "react";

/**
 * The time in seconds when a view renders, for the freshness checks in
 * `shared/progress.mjs`. The view also renders again every minute, so a
 * summary or a working count expires on screen without a new snapshot.
 */
export function useNowSecs(): number {
  const [, setTick] = useState(0);
  useEffect(() => {
    const timer = setInterval(() => setTick((tick) => tick + 1), 60_000);
    return () => clearInterval(timer);
  }, []);
  return Math.floor(Date.now() / 1000);
}
