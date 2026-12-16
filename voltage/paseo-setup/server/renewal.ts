import type { PluginSettings } from "@getpaseo/plugin/server";
import { clearInterval, setInterval } from "node:timers";
import type { hostSettings, HostTarget } from "../shared/settings";
import { configured, runBuzz } from "./buzz";

type Settings = PluginSettings<typeof hostSettings.schema>;
const WAKE_CHECK_MS = 60_000;
const HEALTHY_INTERVAL_MS = 60 * 60_000;
const RETRY_INTERVAL_MS = 5 * 60_000;
const CLI_TIMEOUT_MS = 90_000;

// Started by the server contribution, including on headless daemon startup.
export function startRenewal(settings: Settings, operationRunning: () => boolean) {
  let target: HostTarget | undefined;
  let enabled = false;
  let settingsLoaded = false;
  let settingsReading = false;
  let generation = 0;
  let dueAt = 0;
  let lastClock = Date.now();
  let clockRevision = 0;
  let stopped = false;
  let running: { abort: AbortController; done: Promise<void> } | undefined;

  const check = () => {
    const now = Date.now();
    if (now < lastClock) { dueAt = 0; clockRevision++; }
    lastClock = now;
    if (stopped || !enabled || !configured(target) || running || operationRunning() || now < dueAt) return;
    const snapshot = target;
    const startedAt = now;
    const revision = generation;
    const startedClockRevision = clockRevision;
    const abort = new AbortController();
    const done = (async () => {
      let interval = RETRY_INTERVAL_MS;
      try {
        const result = await runBuzz(["paseo", "renew-gateway"], "", CLI_TIMEOUT_MS, abort.signal, snapshot);
        if (result.code === 0) interval = HEALTHY_INTERVAL_MS;
        try {
          const status = JSON.parse(result.stdout);
          if (status.status === "retry_due" && Number.isFinite(status.expires_at)) {
            const remaining = status.expires_at * 1_000 - Date.now();
            interval = Math.max(WAKE_CHECK_MS, Math.min(RETRY_INTERVAL_MS, remaining / 2));
          }
        } catch { /* Older helpers and failed checks keep the bounded retry interval. */ }
      } catch {
        // Keep trying while the original target remains configured. The CLI
        // retains any candidate that might already have reached the relay.
      } finally {
        running = undefined;
        if (generation !== revision || clockRevision !== startedClockRevision) {
          dueAt = 0;
          check();
        } else dueAt = Math.min(startedAt, Date.now()) + interval;
      }
    })();
    running = { abort, done };
  };

  const setTarget = (state: Awaited<ReturnType<Settings["read"]>>) => {
    if (stopped) return;
    generation++;
    settingsLoaded = true;
    target = state.status === "ready" && state.values.enabled ? state.values : undefined;
    // The environment is a supported personal host configuration before any
    // host settings are saved. An explicit disable or invalid settings stop it.
    enabled = !!target || (state.status === "ready" && state.revision === "missing");
    dueAt = 0;
    running?.abort.abort();
    check();
  };

  const unsubscribe = settings.subscribe(setTarget);
  // A write notification can race the startup read. Only the latest settings
  // can start a child process.
  const tick = () => {
    if (stopped) return;
    if (settingsLoaded) {
      check();
      return;
    }
    if (settingsReading) return;
    settingsReading = true;
    const initialGeneration = generation;
    void settings.read().then(
      state => { if (generation === initialGeneration) setTarget(state); },
      () => { /* Retry on the next tick. */ },
    ).finally(() => { settingsReading = false; });
  };
  tick();
  const timer = setInterval(tick, WAKE_CHECK_MS);
  timer.unref();
  return {
    async pauseForSetup() {
      running?.abort.abort();
      await running?.done;
    },
    stop() {
      stopped = true;
      unsubscribe?.();
      clearInterval(timer);
      running?.abort.abort();
    },
  };
}
