import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { test } from "node:test";
import { waitForDaemon } from "./test-daemon-helper.mjs";

const ready = { localDaemon: "running", connectedDaemon: "reachable", workerPid: 42 };
const options = { env: { HOME: "/fixture" }, timeout: 5000 };

test("daemon readiness waits for a reachable worker in stock Paseo JSON", async () => {
  const daemon = new EventEmitter();
  const responses = [
    new Error("transient status failure"),
    "not JSON",
    "null",
    JSON.stringify({ localDaemon: "stopped", connectedDaemon: "not_probed" }),
    JSON.stringify({ localDaemon: "not_ready", connectedDaemon: "not_probed" }),
    JSON.stringify({ ...ready, localDaemon: "not_ready" }),
    JSON.stringify({ ...ready, connectedDaemon: "unreachable" }),
    JSON.stringify({ ...ready, workerPid: undefined, pid: 42 }),
    JSON.stringify({ ...ready, workerPid: "42" }),
    JSON.stringify({ ...ready, workerPid: 0 }),
    JSON.stringify({ ...ready, workerPid: -1 }),
    JSON.stringify({ ...ready, workerPid: 1.5 }),
    JSON.stringify(ready),
  ];
  const probes = [];
  const exec = async (file, args, opts) => {
    probes.push({ file, args, opts });
    const stdout = responses[probes.length - 1];
    if (stdout instanceof Error) throw stdout;
    return { stdout };
  };
  await waitForDaemon(daemon, exec, "paseo", options);
  assert.equal(probes.length, responses.length);
  for (const { file, args, opts } of probes) {
    assert.equal(file, "paseo");
    assert.deepEqual(args, ["--json", "daemon", "status"]);
    assert.equal(opts.env, options.env);
    assert.equal(opts.timeout, 5000);
  }
  assert.equal(daemon.listenerCount("exit"), 0);
});

test("the 20-second deadline cancels a pending status probe without exposing output", async t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const daemon = new EventEmitter();
  let probe;
  const exec = async (_, args, { signal }) => {
    probe = signal;
    return new Promise((_, reject) => {
      signal.addEventListener("abort", () => reject(new Error("private CLI output")), { once: true });
    });
  };
  const waiting = waitForDaemon(daemon, exec, "paseo", { timeout: 20_000 });
  t.mock.timers.tick(19_999);
  assert.equal(probe.aborted, false);
  t.mock.timers.tick(1);
  assert.equal(probe.aborted, true);
  await assert.rejects(waiting, { message: "Timed out waiting for the daemon" });
  assert.equal(daemon.listenerCount("exit"), 0);
});

test("an exit during a successful probe wins over stale status", async () => {
  const daemon = new EventEmitter();
  const exec = async () => {
    daemon.emit("exit", 1, null);
    return { stdout: JSON.stringify(ready), stderr: "private daemon output" };
  };
  await assert.rejects(waitForDaemon(daemon, exec, "paseo", options), {
    message: "Daemon exited before readiness (code 1)",
  });
  assert.equal(daemon.listenerCount("exit"), 0);
});

test("an already exited daemon reports only a known signal and never probes", async () => {
  for (const [name, reason] of [["SIGTERM", "signal SIGTERM"], ["private data", "unknown status"]]) {
    const daemon = Object.assign(new EventEmitter(), { signalCode: name });
    let probes = 0;
    const exec = async () => { probes++; return { stdout: JSON.stringify(ready) }; };
    await assert.rejects(waitForDaemon(daemon, exec, "paseo", options), {
      message: `Daemon exited before readiness (${reason})`,
    });
    assert.equal(probes, 0);
  }
});
