// The verified speaker of a Buzz post in a shared-thread session.
//
// The client asks for one post at a time, by the event id the bridge put in
// the post's message ID. The answer comes from the signed event through
// `buzz paseo speakers`, and only for an event in the thread of that session
// on the `buzz-threads` provider. Rows that render together share one CLI
// call. Nothing is kept after a call: every answer comes from a relay read
// that starts after its request, so a gateway that has lost the channel gets
// no content from an earlier read, and the daemon holds no message text.
import { run } from "./activity.mjs";
import { failure } from "./threads.mjs";
import { CHANNEL_KEY, PROVIDER, sessionIdOf } from "../shared/threads.mjs";
import { THREAD_KEY } from "../shared/handoffs.mjs";

const HEX64 = /^[0-9a-f]{64}$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const THREAD_LINK = /^buzz:\/\/message\?channel=([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})&id=([0-9a-f]{64})$/;
/**
 * Events per `buzz paseo speakers` call. The shared runner keeps at most
 * 4 MiB of output; 8 posts at the relay's advertised 64 KiB content limit
 * stay under it even when JSON escapes every byte (6x). A larger post that
 * still overflows splits its call in halves.
 */
const BATCH = 8;
/** How long a lookup waits for the rows rendered with it. */
const BATCH_DELAY_MS = 25;
/** CLI calls at once, and requests in progress, duplicates included. */
const MAX_RUNNING = 2;
const MAX_REQUESTS = 512;
const LOOKUP_TIMEOUT_MS = 20_000;
const REFRESH_TIMEOUT_MS = 10_000;

const stopped = () => new Error("the Buzz threads plugin is stopping");

/** A `buzz paseo speakers` row, or null when it is malformed. */
function speakerRow(row) {
  if (!row || typeof row !== "object") return null;
  const { id, root, author, name, agent, you, content } = row;
  if (![id, root, author].every((value) => typeof value === "string" && HEX64.test(value))) return null;
  if (!(name === null || typeof name === "string") || typeof agent !== "boolean" || typeof you !== "boolean" || typeof content !== "string") return null;
  return { id, root, author, name, agent, you, content };
}

/**
 * `speaker({agentId, event}, paseo)` returns `{author, name, role, content}`
 * or rejects with a readable reason. `close()` stops running lookups and fails
 * waiting ones.
 */
export function createSpeakers({ owner, exec = run, delayMs = BATCH_DELAY_MS, refreshTimeoutMs = REFRESH_TIMEOUT_MS }) {
  const stopping = new AbortController();
  const queues = new Map();
  const ready = [];
  const refreshes = new Map();
  let running = 0, active = 0, sequence = 0;
  const cli = (args, timeoutMs) => exec("buzz", args, timeoutMs, stopping.signal);

  /** `promise`, failed after `ms` or at shutdown. */
  const deadline = (promise, ms, what) => new Promise((resolve, reject) => {
    if (stopping.signal.aborted) return reject(stopped());
    const done = (settle) => (value) => {
      clearTimeout(timer);
      stopping.signal.removeEventListener("abort", stop);
      settle(value);
    };
    const timer = setTimeout(() => done(reject)(new Error(`${what} timed out`)), ms);
    const stop = () => done(reject)(stopped());
    stopping.signal.addEventListener("abort", stop, { once: true });
    promise.then(done(resolve), done(reject));
  });

  /**
   * The Paseo agent, read once for all requests that arrive while a read
   * runs. `after` asks for a read that starts after that sequence number, so
   * a check made after a relay lookup never reuses an older snapshot.
   */
  const refresh = (agentId, paseo, after = -1) => {
    // No new session read starts at shutdown, so none is left unhandled.
    if (stopping.signal.aborted) return Promise.reject(stopped());
    const current = refreshes.get(agentId);
    if (current && current.seq > after) return current.promise;
    const entry = { seq: ++sequence, promise: null };
    entry.promise = deadline(Promise.resolve().then(() => paseo.agents.ref(agentId).refresh()), refreshTimeoutMs, "the Paseo session read")
      .finally(() => { if (refreshes.get(agentId) === entry) refreshes.delete(agentId); });
    refreshes.set(agentId, entry);
    return entry.promise;
  };

  /**
   * The one (channel, thread root) route a session may label. Once the
   * plugin has recorded a bridge-reported thread link (handoffs), that link
   * is the route, also after the bridge moves the session; before that, the
   * channel `thread.open` recorded with an imported root as session id.
   */
  const scope = async (agentId, paseo, after) => {
    const { agent } = await refresh(agentId, paseo, after) ?? {};
    if (!agent || agent.id !== agentId) throw new Error(`no Paseo session ${agentId}`);
    if (agent.provider !== PROVIDER) throw new Error(`session ${agentId} is not a Buzz thread`);
    const link = THREAD_LINK.exec(typeof agent.metadata?.[THREAD_KEY] === "string" ? agent.metadata[THREAD_KEY] : "");
    if (link) return { channel: link[1].toLowerCase(), root: link[2] };
    const channel = agent.metadata?.[CHANNEL_KEY];
    const sessionId = sessionIdOf(agent.persistence);
    if (typeof channel === "string" && UUID.test(channel) && typeof sessionId === "string" && HEX64.test(sessionId)) {
      return { channel: channel.toLowerCase(), root: sessionId };
    }
    throw new Error("this session's thread is not recorded yet; open it once from Buzz mentions or its workspace row");
  };

  /** Settle every request of `batch`: each gets its row, or null, or `fail`. */
  const settle = (batch, fail, rows) => {
    // Session reads that start after this point are newer than the relay read.
    const at = sequence;
    for (const [event, waiters] of batch) {
      for (const waiter of waiters) fail ? waiter.reject(fail) : waiter.resolve({ row: rows.get(event) ?? null, at });
    }
  };

  const runBatch = async (channel, batch) => {
    const events = [...batch.keys()];
    try {
      if (stopping.signal.aborted) throw stopped();
      const got = await cli(["--format", "json", "paseo", "speakers", "--channel", channel, "--owner", owner,
        ...events.flatMap((event) => ["--event", event])], LOOKUP_TIMEOUT_MS);
      if (stopping.signal.aborted) throw stopped();
      // The runner kills a call whose output exceeds its bound and returns
      // what it read; the CLI prints only at the end, so output with a
      // failed call means it overflowed. Halves fit, or reach one event.
      if (got.code === -1 && got.stdout.length > 0 && events.length > 1) {
        const half = Math.ceil(events.length / 2);
        await runBatch(channel, new Map(events.slice(0, half).map((event) => [event, batch.get(event)])));
        await runBatch(channel, new Map(events.slice(half).map((event) => [event, batch.get(event)])));
        return;
      }
      if (got.code !== 0) throw failure("speaker lookup failed", got);
      let parsed;
      try { parsed = JSON.parse(got.stdout); } catch { throw new Error("invalid speaker lookup output"); }
      if (!Array.isArray(parsed)) throw new Error("invalid speaker lookup output");
      const rows = new Map();
      for (const raw of parsed) {
        const row = speakerRow(raw);
        if (!row || !batch.has(row.id)) throw new Error("invalid speaker lookup output");
        rows.set(row.id, row);
      }
      settle(batch, null, rows);
    } catch (error) {
      settle(batch, error instanceof Error ? error : new Error(String(error)));
    }
  };

  const pump = () => {
    while (running < MAX_RUNNING && ready.length > 0) {
      const { channel, batch } = ready.shift();
      running += 1;
      void runBatch(channel, batch).finally(() => { running -= 1; pump(); });
    }
  };

  /** Move up to BATCH waiting events of `channel` to a CLI call. */
  const flush = (channel) => {
    const queue = queues.get(channel);
    if (!queue) return;
    clearTimeout(queue.timer);
    queue.timer = null;
    const batch = new Map();
    for (const [event, waiters] of queue.waiting) {
      if (batch.size === BATCH) break;
      batch.set(event, waiters);
      queue.waiting.delete(event);
    }
    if (queue.waiting.size === 0) queues.delete(channel);
    else queue.timer = setTimeout(() => flush(channel), 0);
    ready.push({ channel, batch });
    pump();
  };

  /**
   * `{row, at}`: the `buzz paseo speakers` row of `event` in `channel`, or
   * null when the relay has none, and the session-read sequence number when
   * the relay read ended. A request joins only a read that has not started.
   */
  const lookup = (channel, event) => new Promise((resolve, reject) => {
    if (stopping.signal.aborted) return reject(stopped());
    let queue = queues.get(channel);
    const waiters = queue?.waiting.get(event)
      ?? ready.find((run) => run.channel === channel && run.batch.has(event))?.batch.get(event);
    if (waiters) return waiters.push({ resolve, reject });
    if (!queue) {
      queue = { waiting: new Map(), timer: null };
      queues.set(channel, queue);
    }
    queue.waiting.set(event, [{ resolve, reject }]);
    if (queue.waiting.size >= BATCH) flush(channel);
    else queue.timer ??= setTimeout(() => flush(channel), delayMs);
  });

  return {
    freshScope: (id, paseo) => scope(id, paseo, sequence),
    /**
     * @param {{ agentId: string, event: string }} input
     * @returns {Promise<{ author: string, name: string | null, role: "person" | "agent" | "you", content: string }>}
     */
    async speaker({ agentId, event }, paseo) {
      if (typeof agentId !== "string" || !agentId || agentId.length > 128 || typeof event !== "string" || !HEX64.test(event)) {
        throw new Error("thread.speaker needs an agent id and a 64-character lowercase hex event id");
      }
      if (stopping.signal.aborted) throw stopped();
      // Each request holds a slot from before its first session read to its answer.
      if (active >= MAX_REQUESTS) throw new Error("too many speaker lookups are waiting; retry");
      active += 1;
      try {
        const route = await scope(agentId, paseo);
        const { row, at } = await lookup(route.channel, event);
        // Unknown, or in a thread the relay no longer serves to this gateway.
        if (!row) throw new Error(`event ${event} is not a readable message in this session's channel`);
        if (row.root !== route.root) throw new Error(`event ${event} is not in this session's thread`);
        // The session may have closed or moved while the relay read ran:
        // check it again, with a session read that started after the relay
        // read ended, before any content leaves.
        const now = await scope(agentId, paseo, at);
        if (now.channel !== route.channel || now.root !== row.root) {
          throw new Error(`event ${event} is no longer in this session's thread`);
        }
        if (stopping.signal.aborted) throw stopped();
        // `you`: the owner, or the gateway key the CLI signs with (no profile needed).
        return { author: row.author, name: row.name, role: row.you ? "you" : row.agent ? "agent" : "person", content: row.content };
      } finally {
        active -= 1;
      }
    },

    close() {
      stopping.abort();
      for (const queue of queues.values()) {
        clearTimeout(queue.timer);
        for (const waiters of queue.waiting.values()) for (const waiter of waiters) waiter.reject(stopped());
      }
      queues.clear();
      for (const { batch } of ready.splice(0)) {
        for (const waiters of batch.values()) for (const waiter of waiters) waiter.reject(stopped());
      }
    },
  };
}
