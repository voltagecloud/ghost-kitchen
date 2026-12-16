import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

const load = createRequire(join(process.env.PASEO_TEST_PREFIX, "package.json"));
const { build } = load("esbuild");

test("renewal catches up on wall-clock jumps and serializes retries and target changes", async (t) => {
  const { outputFiles: [bundle] } = await build({
    entryPoints: [fileURLToPath(new URL("./server/renewal.ts", import.meta.url))],
    write: false, bundle: true, format: "esm", platform: "node",
    plugins: [{
      name: "renewal-fixture",
      setup(builder) {
        builder.onResolve({ filter: /^node:timers$/ }, () => ({ path: "timers", namespace: "fixture" }));
        builder.onResolve({ filter: /^\.\/buzz$/ }, () => ({ path: "buzz", namespace: "fixture" }));
        builder.onLoad({ filter: /timers/, namespace: "fixture" }, () => ({
          contents: `export function setInterval(callback) {
            globalThis.renewalTick = callback;
            return { unref() {} };
          }
          export function clearInterval() { delete globalThis.renewalTick; }`,
        }));
        builder.onLoad({ filter: /buzz/, namespace: "fixture" }, () => ({
          contents: "export const configured = () => true; export const runBuzz = (...args) => globalThis.renewalRun(...args);",
        }));
      },
    }],
  });
  const { startRenewal } = await import("data:text/javascript;base64," + Buffer.from(bundle.text).toString("base64"));
  const settle = () => new Promise(resolve => setImmediate(resolve));
  const target = manager => ({ enabled: true, relay: "wss://fixture.example", manager });
  const ready = manager => ({ status: "ready", revision: manager, values: target(manager) });
  let listener;
  let finishStartup;
  let clock = 1_800_000_000_000;
  t.mock.method(Date, "now", () => clock);
  const calls = [];
  let finishRunning;
  globalThis.renewalRun = async (args, input, _timeout, signal, selected) => {
    assert.deepEqual(args, ["paseo", "renew-gateway"]);
    assert.equal(input, "");
    calls.push({ selected, signal });
    if (calls.length === 1 || calls.length === 2) return { code: 2 };
    if (calls.length === 3) await new Promise(resolve => { finishRunning = resolve; signal.addEventListener("abort", resolve, { once: true }); });
    if (calls.length === 4) await new Promise(resolve => signal.addEventListener("abort", resolve, { once: true }));
    if (calls.length === 5) return { code: 1, stdout: JSON.stringify({ status: "retry_due", expires_at: clock / 1000 + 30 }) };
    return { code: 0 };
  };
  const lifecycle = startRenewal({
    read: () => new Promise(resolve => { finishStartup = resolve; }),
    subscribe(next) { listener = next; return () => { listener = undefined; }; },
  }, () => false);
  t.after(() => { lifecycle.stop(); delete globalThis.renewalRun; });

  listener(ready("original"));
  finishStartup(ready("stale"));
  await settle();
  assert.deepEqual(calls.map(call => call.selected.manager), ["original"]);

  clock += 60_000;
  globalThis.renewalTick();
  assert.equal(calls.length, 1);
  clock += 8 * 60 * 60_000;
  globalThis.renewalTick();
  await settle();
  assert.equal(calls.length, 2);

  // Correct a fast wall clock after a failed check; do not wait eight hours.
  clock -= 8 * 60 * 60_000;
  globalThis.renewalTick();
  globalThis.renewalTick();
  assert.equal(calls.length, 3);
  clock -= 60_000;
  globalThis.renewalTick();
  finishRunning();
  await settle();
  assert.equal(calls.length,4,"clock correction survives completion of an active check");
  listener(ready("changed"));
  await settle();
  assert.equal(calls[3].signal.aborted, true);
  assert.equal(calls[4].selected.manager, "changed");

  clock += 60_000;
  globalThis.renewalTick();
  await settle();
  assert.equal(calls.length, 6, "near-expiry retry must not wait an hour");

  listener({ status: "invalid", revision: "disabled", error: "invalid settings" });
  clock += 8 * 60 * 60_000;
  globalThis.renewalTick();
  await settle();
  assert.equal(calls.length, 6);
  lifecycle.stop();
  assert.equal(listener, undefined);
  assert.equal(globalThis.renewalTick, undefined);
});
