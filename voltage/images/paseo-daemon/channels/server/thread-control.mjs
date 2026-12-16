// Pause all agents and Resume (Decision 5): publish the thread control as the
// daemon's gateway with `buzz paseo thread-control`. A stop is never rate
// limited, because it is the safety control; a resume of the same thread
// waits a few seconds after the last one. One control per thread runs at once.

import { run } from "./activity.mjs";
import { controlArgs } from "../shared/thread-view.mjs";

const TIMEOUT_MS = 30_000;
export const RESUME_INTERVAL_MS = 5_000;

export function createThreadControl({ exec = run, now = Date.now } = {}) {
  const requests = new AbortController();
  const running = new Set();
  const resumed = new Map();
  return {
    async control(input) {
      const args = controlArgs(input);
      const key = `${input.channel}/${input.root}`;
      if (running.has(key)) throw new Error("A pause or resume for this thread is still being sent.");
      if (input.action === "resume" && now() - (resumed.get(key) ?? -Infinity) < RESUME_INTERVAL_MS) {
        throw new Error("Wait a few seconds before resuming again.");
      }
      running.add(key);
      try {
        const result = await exec("buzz", args, TIMEOUT_MS, requests.signal);
        if (result.code !== 0) {
          throw new Error(input.action === "stop"
            ? "Buzz did not confirm the pause. The agents may still be running; try again."
            : "Buzz did not confirm the resume; try again.");
        }
        if (input.action === "resume") {
          resumed.set(key, now());
          if (resumed.size > 256) resumed.delete(resumed.keys().next().value);
        }
        return { accepted: true, action: input.action };
      } finally {
        running.delete(key);
      }
    },
    close() { requests.abort(); },
  };
}
