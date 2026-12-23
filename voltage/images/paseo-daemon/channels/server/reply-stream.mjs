// Live wake-ups for the threads of shared chats, from `buzz paseo replies`.
// A line only says that something arrived: the caller reads and checks it.
import { spawn } from "node:child_process";

const HEX64 = /^[0-9a-f]{64}$/;
const MAX_LINE = 4096;
export const RESTART_MS = [1000, 5000, 30_000, 60_000];

/**
 * Follow the given threads. `onConnected` means earlier replies need one read;
 * `onReply(eventId)` follows for each new one. While `live()` is false, for
 * example with a CLI that lacks the command, the caller has to poll.
 */
export function createReplyStream({ onConnected, onReply, onDown = () => {}, spawnStream = spawn, delays = RESTART_MS, log = (_message = "") => {} }) {
  let child = null, timer = null, wanted = "", args = [], up = false, reported = false, failures = 0, closed = false;
  const kill = (process) => { if (process?.pid) { try { globalThis.process.kill(-process.pid, "SIGKILL"); } catch { /* Already gone. */ } } };
  const down = (reason) => {
    // Once per outage, also for a stream that never came up.
    if (reason && !reported) { reported = true; log(`shared chat replies are read on a timer: ${reason}`); }
    if (up) { up = false; onDown(); }
  };
  const start = () => {
    timer = null;
    if (closed || !args.length) return;
    let process, buffer = "", settled = false;
    const finish = () => {
      if (settled) return;
      settled = true;
      kill(process);
      if (child !== process) return;
      child = null;
      if (closed) return;
      down("the reply stream stopped");
      timer = setTimeout(start, delays[Math.min(failures++, delays.length - 1)]);
      timer.unref?.();
    };
    try { process = spawnStream("buzz", ["paseo", "replies", ...args], { detached: true, stdio: ["ignore", "pipe", "ignore"] }); }
    catch { child = process = null; finish(); return; }
    child = process;
    process.on("error", finish);
    process.on("close", finish);
    // A failed spawn has no pipes; its error event follows.
    if (!process.stdout) return;
    process.stdout.setEncoding("utf8");
    process.stdout.on("data", (chunk) => {
      if (settled || child !== process) return;
      buffer += chunk;
      try {
        for (let at = buffer.indexOf("\n"); at >= 0; at = buffer.indexOf("\n")) {
          const line = JSON.parse(buffer.slice(0, at));
          buffer = buffer.slice(at + 1);
          if (line?.type === "reply" && HEX64.test(line.event_id)) onReply(line.event_id);
          else if (line?.type === "status" && line.status === "connected") { up = true; reported = false; failures = 0; onConnected(); }
          else if (line?.type === "status") down(typeof line.message === "string" ? line.message.slice(0, 200) : "the relay connection was lost");
        }
        if (buffer.length > MAX_LINE) throw new Error("reply line too long");
      } catch { finish(); }
    });
  };
  return {
    live: () => up,
    /** Watch exactly these `{channel, root}` threads; none stops the stream. */
    follow(threads) {
      if (closed) return;
      const roots = [...new Set(threads.map(({ root }) => root))].sort(), channels = [...new Set(threads.map(({ channel }) => channel))].sort();
      const next = JSON.stringify([channels, roots]);
      if (next === wanted) return;
      wanted = next;
      args = roots.length ? [...channels.flatMap((channel) => ["--channel", channel]), ...roots.flatMap((root) => ["--root", root])] : [];
      const old = child;
      child = null; failures = 0;
      clearTimeout(timer);
      kill(old);
      down();
      start();
    },
    close() { closed = true; clearTimeout(timer); const old = child; child = null; up = false; kill(old); },
  };
}
