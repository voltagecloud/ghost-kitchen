import { watch } from "node:fs";
import path from "node:path";

// Watch parents because Kubernetes rotates a ..data symlink and other
// publishers rename files. Install before reading, coalesce bursts, and keep
// the reconciliation deadline for silent mounts and missed notifications.
export function watchInputs(files, reconcile, intervalMs) {
  const inputs = new Map();
  for (const file of files) {
    const dir = path.dirname(file);
    if (!inputs.has(dir)) inputs.set(dir, new Set());
    inputs.get(dir).add(path.basename(file));
  }
  const active = new Map();
  let timer, running = false, pending = false, closed = false;

  function changed() {
    if (closed || pending) return;
    pending = true;
    if (!running) {
      clearTimeout(timer);
      timer = setTimeout(run, 25);
    }
  }

  async function run() {
    running = true;
    pending = false;
    for (const [dir, names] of inputs) {
      if (active.has(dir)) continue;
      try {
        const watcher = watch(dir, (_, name) => {
          if (!name || name === "..data" || names.has(name)) changed();
        });
        active.set(dir, watcher);
        watcher.on("error", () => watcher.close());
        watcher.on("close", () => active.delete(dir));
      } catch { /* Missing mount or watch limit. Retry during reconciliation. */ }
    }
    await reconcile();
    running = false;
    if (!closed) timer = setTimeout(run, pending ? 25 : intervalMs);
  }
  void run();
  return () => {
    closed = true;
    clearTimeout(timer);
    for (const watcher of active.values()) watcher.close();
  };
}
