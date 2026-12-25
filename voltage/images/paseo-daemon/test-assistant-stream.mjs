// One deadline covers the first event, terminal delivery and stream shutdown.
// A stuck generator can queue return() behind next(), so never await it on timeout.
import assert from "node:assert/strict";

export async function drainTurn(label, open, provider, timeoutMs = 10_000) {
  let timer, iterator;
  let lastEvent = "none";
  const deadline = new Promise((_, reject) => {
    timer = setTimeout(() => {
      reject(new Error(`Timed out draining ${label} (last event: ${lastEvent})`));
      void Promise.resolve().then(() => iterator?.return?.()).catch(() => {});
    }, timeoutMs);
  });
  async function drain() {
    iterator = open()[Symbol.asyncIterator]();
    let turnId;
    let completions = 0;
    for await (const event of iterator) {
      lastEvent = event.type;
      if (event.type === "turn_started") turnId ??= event.turnId;
      if (event.type === "turn_completed") {
        assert.equal(event.provider, provider, label);
        assert.ok(turnId, label);
        assert.equal(event.turnId, turnId, label);
        completions++;
      }
    }
    assert.equal(completions, 1, `${label} must deliver exactly one completion`);
  }
  try {
    await Promise.race([drain(), deadline]);
  } finally {
    clearTimeout(timer);
  }
}
