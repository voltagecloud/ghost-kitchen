import { constants } from "node:os";
import { setTimeout as delay } from "node:timers/promises";

// Stock Paseo exits successfully even for stopped/not_ready. A connected
// socket can also outlive a failed status RPC, which has no worker PID.
function workerReady(stdout) {
  try {
    const status = JSON.parse(stdout);
    return status?.localDaemon === "running"
      && status.connectedDaemon === "reachable"
      && Number.isSafeInteger(status.workerPid)
      && status.workerPid > 0;
  } catch {
    return false;
  }
}

export async function waitForDaemon(daemon, exec, paseocli, options) {
  // Cancel an in-flight probe too. Keep the fixture's original per-call timeout.
  const controller = new AbortController();
  const { signal } = controller;
  const timer = setTimeout(() => controller.abort(new Error("Timed out waiting for the daemon")), 20_000);
  const onExit = (code, name) => {
    const reason = Number.isInteger(code) ? `code ${code}`
      : Object.hasOwn(constants.signals, name) ? `signal ${name}` : "unknown status";
    controller.abort(new Error(`Daemon exited before readiness (${reason})`));
  };
  daemon.once("exit", onExit);
  try {
    if (daemon.exitCode != null || daemon.signalCode != null) onExit(daemon.exitCode, daemon.signalCode);
    signal.throwIfAborted();
    for (;;) {
      // Errors can contain the temporary home, daemon output and CLI arguments.
      const result = await exec(paseocli, ["--json", "daemon", "status"], { ...options, signal })
        .catch(() => null);
      signal.throwIfAborted();
      if (result && workerReady(result.stdout)) return;
      await delay(50, undefined, { signal });
    }
  } catch (error) {
    throw signal.aborted ? signal.reason : error;
  } finally {
    clearTimeout(timer);
    daemon.off("exit", onExit);
  }
}
