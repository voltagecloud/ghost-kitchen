// Join a channel thread in place: open it as a Paseo session on the
// thread-mode provider, and read the channel members the composer mentions.
//
// The plugin API of Paseo 0.16 has no agent import. `paseo import` sends the
// daemon the same import request, and the bridge's `session/load` replays the
// thread from its root id. The plugin process is a fork of the daemon, so the
// CLI reaches it with the daemon's own PASEO_HOME.
import { homedir } from "node:os";
import path from "node:path";
import { rootWorkspace, run, threadRoot } from "./activity.mjs";
import { CHANNEL_KEY, PROVIDER, importId, holdsSession, isOrderUpWorkerText, profileName, sessionIdOf } from "../shared/threads.mjs";
import { IMPORT_KEY, bridgeProvider, enqueueBinding, liveBinding, readBudget, reusedProviders, workerKey } from "./handoffs.mjs";
import { THREAD_KEY, storedThread } from "../shared/handoffs.mjs";
import { createSessionRecords } from "./session-records.mjs";

const HEX64 = /^[0-9a-f]{64}$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
/** The session alias the bridge records on a thread root it started (bridge.rs). */
const ALIAS = /^buzz-acp:([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})$/i;
const IMPORT_TIMEOUT_MS = 60_000;
const AGENT_PAGE = 200;
// A key that never changes, so activity cannot move a session past a cursor.
const AGENT_SORT = [{ key: "created_at", direction: "asc" }];
/** Every unarchived agent, background ones included. Archived history is not listed. */
export const liveAgents = (paseo, cursor) => paseo.agents.list({
  filter: { includeArchived: false, includeBackground: true }, sort: AGENT_SORT,
  page: { limit: AGENT_PAGE, ...(cursor ? { cursor } : {}) },
});
const MAX_MEMBERS = 1000;
const PROFILE_BATCH = 200;
/** Requests that run CLI helpers at once, and requests that may wait for a slot. */
const MAX_ACTIVE = 4;
const MAX_WAITING = 16;

const tagValue = (event, name) => event.tags?.find((tag) => Array.isArray(tag) && tag[0] === name)?.[1];
const isOrderUpManagedAgent = (agent) =>
  Boolean(agent?.background || agent?.labels?.["order-up.run"] || agent?.labels?.["kitchen.run"]);
/** The error a failed CLI run printed on stderr, as `what: detail`. */
export function failure(what, result) {
  let detail;
  for (const text of [result.stderr ?? "", ...(result.stderr ?? "").trim().split("\n").reverse()]) {
    try {
      const parsed = JSON.parse(text);
      detail = typeof parsed?.error === "object" ? parsed.error?.message : parsed?.message;
      if (typeof detail === "string" && detail.trim()) break;
    } catch { /* Not JSON; try the next line. */ }
    detail = undefined;
  }
  detail ??= result.code === -1 ? "timed out, exceeded its output bound, or could not start" : `exit code ${result.code}`;
  return new Error(`${what}: ${detail.trim().slice(0, 300)}`);
}

/**
 * True when an older CLI refused `--with-shared`: exit 1 and a JSON `user_error`
 * on stderr whose message names the unexpected argument. Any other failure is not a fallback.
 */
function rejectsWithShared(result) {
  if (result.code !== 1) return false;
  const stderr = (result.stderr ?? "").trim();
  for (const text of [stderr, ...stderr.split("\n")]) {
    try {
      const parsed = JSON.parse(text);
      if (parsed?.error === "user_error" && typeof parsed.message === "string"
        && parsed.message.includes("unexpected argument '--with-shared' found")) return true;
    } catch { /* Not JSON; try the next line. */ }
  }
  return false;
}

function parse(what, stdout) {
  try { return JSON.parse(stdout); } catch { throw new Error(`invalid ${what} output`); }
}

const movedSession = () => Object.assign(
  new Error("This session has moved to another thread. Refresh the handoff."), { moved: true });

/**
 * `open({channel, root, directory?}, paseo)` returns `{agentId, imported}` for
 * the thread session; `members({channel})` returns `{members: [{pubkey, name, role}]}`.
 * `importNew` is `open` for the thread watcher: it never revives an archived
 * session, and answers `{agentId, imported: false, archived: true}` instead.
 * Both reject with a readable error; nothing is retried behind the caller.
 * At most MAX_ACTIVE requests run helpers at once and MAX_WAITING wait; more
 * are refused. Paseo gives RPC handlers no cancellation, so a request runs
 * until its helpers finish; `close()` stops them all.
 */
export function createThreads({ owner, exec = run, home = homedir(), providers = reusedProviders(), startupReceiptLookup, records }) {
  const opening = new Map();
  const reading = new Map();
  const waiting = [];
  const listeners = new Set();
  const reservations = new Set();
  const stopping = new AbortController();
  records ??= createSessionRecords(path.join(process.env.PASEO_HOME ?? path.join(home, ".paseo"), "agents"), { signal: stopping.signal });
  let active = 0;
  let signer = null;
  const cli = (command, args, timeoutMs) => exec(command, args, timeoutMs, stopping.signal);
  /** Fail a request that resumes after `close()`, before it changes anything. */
  const alive = () => {
    if (stopping.signal.aborted) throw new Error("the Buzz threads plugin is stopping");
  };

  /** Run `work` within the bounds; a request beyond them fails at once. */
  const bounded = (work) => new Promise((resolve, reject) => {
    if (stopping.signal.aborted) return reject(new Error("the Buzz threads plugin is stopping"));
    const start = () => {
      active += 1;
      Promise.resolve().then(work).then(resolve, reject).finally(() => {
        active -= 1;
        waiting.shift()?.start();
      });
    };
    if (active < MAX_ACTIVE) start();
    else if (waiting.length < MAX_WAITING) waiting.push({ start, reject });
    else reject(new Error("too many Ghost Kitchen channel requests are running; retry"));
  });

  /**
   * Serialize worker and normal opens, since only workers may reuse dedicated
   * agents. Within one mode a request joins the running open, except
   * that an `open`, which revives, does not take the answer of an `importNew`
   * that found the session archived: it runs once that one settles.
   */
  const openOnce = (key, revive, worker, work) => {
    const running = opening.get(key);
    if (running && running.worker === worker && (running.revive || !revive)) return running.run;
    // A rejected enqueue must not replace the open that still owns this key.
    if (waiting.length >= MAX_WAITING) return Promise.reject(new Error("too many Ghost Kitchen channel requests are running; retry"));
    // Reserve the queue slot at arrival, including a different mode
    // waiting for its predecessor on this root.
    const run = bounded(async () => {
      if (running) {
        const prior = await running.run.catch(() => null);
        alive();
        if (running.worker === worker && prior && !prior.archived) return prior;
      }
      return work();
    });
    const entry = { run: run.finally(() => { if (opening.get(key) === entry) opening.delete(key); }), revive, worker };
    opening.set(key, entry);
    return entry.run;
  };

  /** One run per key at a time; a request for a running key joins it. */
  const shared = (runs, key, work) => {
    let pending = runs.get(key);
    if (!pending) {
      pending = bounded(work).finally(() => runs.delete(key));
      runs.set(key, pending);
    }
    return pending;
  };

  /**
   * The channels this daemon may open threads in: the owner's workspaces, and
   * the `shared` channels `workspace list` reports when the CLI has them
   * (`[{channel, name, directory, can_post}]`; an older CLI prints a bare array of
   * workspaces). The output is an array, or an object with `workspaces` and `shared`.
   */
  const listWorkspaces = async () => {
    // `--with-shared` adds the shared channels; an older CLI rejects the flag,
    // and then only the owned list is read. Any other failure propagates: an
    // owned-only list would make every shared channel look left.
    let listed = await cli("buzz", ["paseo", "workspace", "list", "--owner", owner, "--with-shared"]);
    if (rejectsWithShared(listed)) listed = await cli("buzz", ["paseo", "workspace", "list", "--owner", owner]);
    if (listed.code !== 0) throw failure("workspace list failed", listed);
    const output = parse("workspace list", listed.stdout);
    const owned = Array.isArray(output) ? output : output?.workspaces;
    const shared = Array.isArray(output) ? [] : output?.shared ?? [];
    const valid = (ws) => typeof ws?.directory === "string" && ws.directory && !ws.directory.includes("/") && !ws.directory.startsWith(".")
      && typeof ws.channel === "string" && UUID.test(ws.channel);
    // A shared directory is `@` and its channel; an owned one never starts with `@`.
    const ownedOk = (ws) => valid(ws) && !ws.directory.startsWith("@");
    const sharedOk = (ws) => valid(ws) && ws.directory === `@${ws.channel.toLowerCase()}`;
    if (!Array.isArray(owned) || !Array.isArray(shared) || !owned.every(ownedOk) || !shared.every(sharedOk)) {
      throw new Error("invalid workspace list output");
    }
    return [...owned, ...shared];
  };

  /** The thread root `root`, read through `messages thread`, which checks its channel. */
  const readRoot = async (channel, root) => {
    // The command always returns the root; `--limit 1` bounds the replies read with it.
    const got = await cli("buzz", ["--format", "json", "messages", "thread", "--channel", channel, "--event", root, "--limit", "1"]);
    if (got.code !== 0) throw failure("thread read failed", got);
    const events = parse("thread read", got.stdout);
    const event = Array.isArray(events) ? events.find((candidate) => candidate?.id === root) : undefined;
    if (!event || threadRoot(event) !== root) throw new Error(`event ${root} is not a thread root`);
    if (tagValue(event, "h")?.toLowerCase() !== channel) throw new Error(`thread ${root} is not in channel ${channel}`);
    if (event.kind !== 9) throw new Error(`only chat threads (kind 9) open as a session; ${root} is kind ${event.kind}`);
    return event;
  };

  /**
   * The gateway's own pubkey: the author of the roots its bridges start. Null
   * only when the read succeeds and the gateway has no profile. A failed read
   * fails the request, so a missed alias never imports a second session.
   */
  const gateway = async () => {
    if (signer) return signer;
    const got = await cli("buzz", ["--format", "compact", "users", "get"]);
    if (got.code !== 0) throw failure("gateway profile read failed", got);
    const users = parse("gateway profile", got.stdout);
    if (!Array.isArray(users)) throw new Error("invalid gateway profile output");
    if (users.length === 0) return null;
    const pubkey = users[0]?.pubkey;
    if (typeof pubkey !== "string" || !HEX64.test(pubkey)) throw new Error("invalid gateway profile output");
    signer = pubkey;
    return signer;
  };

  /** The session ids of this thread: its root, and the alias of a root this daemon started. */
  const sessionsOf = async (event) => {
    const tag = tagValue(event, "d") ?? "";
    // A bridge that started by importing a root uses that hex handle as
    // the routing tag on /fresh. It only identifies a candidate for a live check.
    const alias = ALIAS.exec(tag)?.[1]?.toLowerCase() ??
      /^buzz-acp:([0-9a-f]{64})$/.exec(tag)?.[1];
    // Only the owner's and the gateway's roots name a session of this daemon.
    if (alias && (event.pubkey === owner || event.pubkey === await gateway())) return [event.id, alias];
    return [event.id];
  };

  /** The thread's agent, preferring a live one to an archived one; null when there is none. */
  const findAgent = async (paseo, sessions, channel, worker = false, revive = true, { recovering, committed, aliasFound } = {}) => {
    const thread = `buzz://message?channel=${channel}&id=${sessions[0]}`;
    // Bound the entire search, including older pages of unrelated workers.
    const { check, read } = readBudget(stopping.signal);
    const abandoned = worker && !recovering && startupReceiptLookup ? await read(startupReceiptLookup) : undefined;
    let remaining = 128;
    const history = (run) => {
      if (--remaining < 0) throw new Error("Worker search incomplete. Try again.");
      return read(run);
    };
    let moved = false, unresolved = false, revivable = true;
    let cursor, archived = null, stored = false;
    // Paseo revives any archived record of a worker's handle, so one that moved blocks them all.
    const movedWorkers = new Set();
    // Unarchived agents first; then only the records that name this thread.
    const seen = new Set(), cursors = new Set();
    for (;;) {
      let listed, entries;
      if (stored) {
        const found = await read(() => records(sessions, thread))
          .catch((error) => { throw Object.assign(error, { recordLookup: true }); });
        // Unarchived now but absent above: it changed while we looked.
        if (found.some((agent) => !agent.archivedAt && !seen.has(agent.id) && agent.persistence?.provider === PROVIDER)) {
          throw new Error("Paseo did not list this thread's unarchived session. Retry to open it.");
        }
        entries = found.filter((agent) => agent.archivedAt).map((agent) => ({ agent }));
      } else {
        listed = await read(() => liveAgents(paseo, cursor));
        entries = [...(listed?.entries ?? [])];
        for (const { agent } of entries) seen.add(agent.id);
        // Reconcile only the exact import: an unrelated stalled alias must not
        // hide a committed session on a later page. It is still checked below.
        if (recovering) {
          entries = entries.filter(({ agent }) => !agent.archivedAt &&
            agent.persistence?.provider === PROVIDER && holdsSession(agent.persistence, sessions[0]));
          if (entries.length) committed?.();
        }
      }
      const priority = ({ agent }) => storedThread(agent) === thread || sessions.includes(sessionIdOf(agent?.persistence));
      if (worker) entries.sort((a, b) => Number(priority(b)) - Number(priority(a)));
      for (const { agent } of entries) {
        check();
        const handle = agent?.persistence;
        const foreign = Boolean(agent?.metadata?.[CHANNEL_KEY] && agent.metadata[CHANNEL_KEY] !== channel);
        const exact = holdsSession(handle, sessions[0]);
        // Order Up managed workers live in background workspaces and must never
        // be revived or duplicated into visible foreground sessions.
        if (isOrderUpManagedAgent(agent)) {
          if (!sessions.some((id) => holdsSession(handle, id)) && storedThread(agent) !== thread) continue;
          if (recovering && foreign) { moved = true; continue; }
          return agent;
        }
        const dedicated = handle?.provider !== PROVIDER;
        if (dedicated) {
          if (!worker) continue;
          const bridge = await read(() => bridgeProvider(agent, providers));
          const flags = bridge?.command ?? [];
          const at = flags.indexOf("--channel");
          if (!workerKey(bridge, owner) || (at >= 0 && flags[at + 1] !== channel)) continue;
        }
        // Even idle bridges can be ahead of the metadata recorder. A failed
        // read must not hide a later verified match or allow a duplicate import.
        const handles = [sessionIdOf(handle), handle?.nativeHandle];
        if (!dedicated && HEX64.test(sessions[1]) && handles.includes(sessions[1])) aliasFound?.(agent);
        const matches = sessions.some((id) => holdsSession(handle, id));
        let recorded = storedThread(agent);
        if (!agent.archivedAt && (worker || matches || recorded === thread)) {
          let collision = false;
          try {
            const live = await liveBinding(paseo, agent.id, {
              read: history, abandoned,
              ordinaryRoot: worker ? undefined : sessions[0],
              // A later page can invalidate this snapshot. Keep collision
              // evidence even when the final confirmation cannot be used.
              observed: (route) => { if (route === thread) collision = true; },
            });
            check();
            if (live.current.provider !== agent.provider) throw new Error("Worker provider changed");
            if (live.pending === thread) {
              unresolved = true;
              continue;
            }
            recorded = live.recorded;
          } catch {
            check();
            // A failed switch cannot own an unrelated relay root. Only a
            // matching route, native handle or trusted alias can collide.
            if (remaining < 0) throw new Error("Worker search incomplete. Try again.");
            // A later unconfirmed switch can obscure the original marker.
            // Keep that child as a collision until its route is known.
            if (collision || recorded === thread || matches || abandoned?.(agent.id, thread)) unresolved = true;
            continue;
          }
        }
        if (dedicated) {
          if (agent.archivedAt && exact && (foreign || (recorded && recorded !== thread))) movedWorkers.add(agent.provider);
          if (recorded !== thread) {
            if (sessionIdOf(handle) === sessions[0]) moved = true;
            continue;
          }
          if (handle?.provider && handle.provider !== agent.provider) throw new Error("Worker provider changed");
          if (!agent.archivedAt) return agent;
          if (foreign) continue;
          if (sessionIdOf(handle) === sessions[0]) archived ??= agent;
          continue;
        }
        if ((worker || sessions[1]?.length === 64) && !agent.archivedAt && !recorded && matches && !handles.includes(sessions[0])) {
          unresolved = true;
          continue;
        }
        if (recorded !== thread && !matches) continue;
        // A failed confirmation can leave a revived exact handle live. Never
        // repair its conflicting channel on retry. A live /fresh route with
        // a different handle can still repair the old channel mark.
        if ((recorded && recorded !== thread) || (foreign && (exact || recorded !== thread || agent.archivedAt))) {
          // An alias can be bypassed by importing the exact root. A native
          // handle equal to the requested root would collide on reimport.
          moved ||= exact;
          // Paseo would pick any archived record of this handle to revive.
          if (exact && agent.archivedAt) revivable = false;
          continue;
        }
        if (!agent.archivedAt) return agent;
        // A live chat can follow /fresh while an archived one loads from
        // its original handle. Never replay another root on revival.
        if (!revive || sessionIdOf(handle) === sessions[0]) archived ??= agent;
        else if (exact) moved = true;
      }
      if (!stored && listed?.pageInfo?.hasMore) {
        cursor = listed.pageInfo.nextCursor;
        if (!cursor || cursors.has(cursor)) throw new Error("the Paseo agent list did not advance; retry");
        cursors.add(cursor);
        continue;
      }
      if (recovering) {
        if (moved) throw movedSession();
        return null;
      }
      if (!stored) {
        stored = true;
        continue;
      }
      if (unresolved) throw new Error("Worker binding unavailable. Try again.");
      if ((moved && (!archived || (revive && !revivable))) || (revive && archived && movedWorkers.has(archived.provider))) {
        throw movedSession();
      }
      return archived;
    }
  };

  /**
   * Tell the listeners that this thread has a session: just created by an
   * import, or found live. Awaited, so a listener's durable record is written
   * before the open returns; a listener's failure never fails the open.
   */
  const opened = async (channel, root, event, change = "existing") => {
    for (const listener of [...listeners]) {
      try { await listener({ channel, root, change, at: Number(event.created_at) || 0 }); } catch { /* The open stands. */ }
    }
  };

  /**
   * Record the channel on the session; the composer's mention control reads
   * it. A session whose id is `root` was imported for that thread, so it also
   * records the thread when it has none, which places it on its workspace's
   * board at once. A recorded thread stays: a `/fresh` turn may have moved the
   * session to a newer one, and a session found by its alias may have moved.
   */
  const finish = (paseo, agent, channel, imported, sessionId, event, worker, change = "existing") => {
    if (change !== "existing") for (const reserve of reservations) reserve(change);
    const root = event.id;
    const verified = () => opened(channel, root, event, change);
    const budget = readBudget(stopping.signal);
    return budget.read(() => enqueueBinding(agent.id, () => repair(paseo, agent, channel, imported, sessionId, root, worker, budget, verified)));
  };

  const repair = async (paseo, agent, channel, imported, sessionId, root, worker, budget, verified) => {
    budget.check();
    const link = `buzz://message?channel=${channel}&id=${root}`;
    const patch = {};
    // A successful import can outlive a failed metadata write. Re-read
    // the binding inside the same queue used by the bridge turn hooks.
    if (worker || !imported || (sessionId === root && !storedThread(agent) && !agent.metadata?.[IMPORT_KEY] && paseo.agents.ref(agent.id).timeline)) {
      const live = await liveBinding(paseo, agent.id, {
        read: budget.read, ordinaryRoot: worker ? undefined : root,
      }).catch(() => null);
      budget.check();
      if (!live) throw new Error("Could not confirm the imported history. Try again.");
      agent = live.current;
      if (isOrderUpManagedAgent(agent)) throw new Error("Worker binding changed. Try again.");
      if (holdsSession(agent.persistence, root) && agent.metadata?.[CHANNEL_KEY] &&
          agent.metadata[CHANNEL_KEY] !== channel) throw new Error("Worker binding changed. Try again.");
      const exact = sessionIdOf(agent.persistence);
      const ordinary = !worker && !imported && exact === sessionId && (exact === root || UUID.test(exact));
      if (agent.provider !== PROVIDER || (live.recorded ? live.recorded !== link :
          !ordinary && (agent.activeTurn || exact !== root))) {
        throw new Error("Worker binding changed. Try again.");
      }
      if (ordinary && agent.activeTurn && !live.recorded) {
        await verified();
        return { agentId: agent.id, imported };
      }
      sessionId = exact;
      if (live.position && sessionId === root) patch[IMPORT_KEY] = { ...live.position, link };
    }
    await verified();
    if (agent.metadata?.[CHANNEL_KEY] !== channel) patch[CHANNEL_KEY] = channel;
    if (sessionId === root && !storedThread(agent)) patch[THREAD_KEY] = link;
    if (Object.keys(patch).length > 0) {
      try {
        budget.check();
        await paseo.agents.ref(agent.id).setMetadata(patch);
      } catch (error) {
        throw new Error(`thread session ${agent.id} is open, but recording its channel failed: ${error?.message ?? error}; retry`);
      }
    }
    return { agentId: agent.id, imported };
  };

  const openNow = async (channel, root, directory, paseo, revive, admit, worker) => {
    const workspaces = (await listWorkspaces()).filter((ws) => ws.channel.toLowerCase() === channel);
    if (workspaces.length === 0) throw new Error(`no Paseo workspace is bound to channel ${channel}`);
    const event = await readRoot(channel, root);
    // A teammate's job is internal on recipient daemons too. Leave the
    // explicit open path and its separate managed-agent checks intact.
    if (!revive && isOrderUpWorkerText(event.content)) {
      return { agentId: null, imported: false, background: true };
    }
    // A root the owner or the gateway started in a workspace names it;
    // otherwise the workspace the request came from, when it is bound to
    // this channel; otherwise the newest workspace of the channel.
    // Only a root that names a workspace needs the gateway's key, to check who signed it.
    const tagged = rootWorkspace(event, new Set([event.pubkey]));
    const named = tagged !== null && (event.pubkey === owner || event.pubkey === await gateway()) ? tagged : null;
    const workspace = (named === null ? undefined : workspaces.find((ws) => ws.slug === named))
      ?? workspaces.find((ws) => ws.directory === directory) ?? workspaces[0];
    const sessions = await sessionsOf(event);
    let alias;
    const found = await findAgent(paseo, sessions, channel, worker, revive, { aliasFound: agent => { alias = agent; } });
    if (found && isOrderUpManagedAgent(found)) return background(found, revive);
    if (found && found.persistence?.provider !== PROVIDER) return openDedicated(found, root);
    if (found && !found.archivedAt) return finish(paseo, found, channel, false, sessionIdOf(found.persistence), event, worker);
    // The owner archived this thread's session; only the owner revives it.
    if (found && !revive) return { agentId: found.id, imported: false, archived: true };
    // The daemon unarchives an archived session only at its recorded cwd.
    const cwd = found ? found.cwd : path.join(home, "workspaces", workspace.directory);
    const sessionId = root;
    alive();
    const dispatch = () => cli("paseo", ["import", "--json", "--provider", PROVIDER, "--cwd", cwd, "--", importId(sessionId)], IMPORT_TIMEOUT_MS);
    const imported = admit ? await admit(dispatch, sessions, alias) : await dispatch();
    const change = found ? "revived" : "created";
    let agentId;
    try {
      if (imported.code !== 0) throw failure("import failed", imported);
      agentId = parse("import", imported.stdout)?.agentId;
      if (typeof agentId !== "string" || !agentId) throw new Error("import did not return an agent id");
    } catch (error) {
      // The daemon may have committed before a timeout, or another client won.
      // Either way, a newly visible session consumes capacity.
      // A guard refusal can name a session of another thread or channel.
      let committed = false;
      const raced = await findAgent(paseo, sessions, channel, worker, revive, {
        recovering: true, committed: () => { committed = true; },
      }).catch((lookup) => lookup);
      // A committed import holds a bridge slot even when its checks refuse it.
      if (committed && (raced instanceof Error || !raced || isOrderUpManagedAgent(raced))) {
        for (const reserve of reservations) reserve(change);
      }
      if (raced instanceof Error) {
        if (raced.moved && /already imported/i.test(error.message)) throw raced;
      } else if (raced) {
        if (isOrderUpManagedAgent(raced)) return background(raced, revive);
        return finish(paseo, raced, channel, false, sessionIdOf(raced.persistence), event, worker, change);
      }
      if (/already imported/i.test(error.message)) {
        throw new Error(`${error.message}; it could not be matched to this thread yet. Retry, or refresh the handoff.`);
      }
      throw error;
    }
    const { current, skipped } = await confirm(paseo, agentId, `buzz://message?channel=${channel}&id=${root}`, channel, revive, change);
    if (skipped) return skipped;
    return finish(paseo, { id: agentId, metadata: current.metadata ?? null }, channel, true, sessionId, event, worker, change);
  };

  /** The watcher skips a background session; Open explains it. */
  const background = (agent, revive) => {
    if (!revive) return { agentId: agent.id, imported: false, background: true };
    throw new Error("This thread belongs to a background Order Up worker; follow its live card in the originating conversation.");
  };

  /**
   * A record can change between the lookup and the import, and Paseo revives it
   * without asking whose it is. Read the session the import returned, and
   * archive it again when it is not this thread's to open.
   */
  const confirm = async (paseo, agentId, link, channel, revive, change) => {
    const ref = paseo.agents.ref(agentId);
    const { agent } = await readBudget(stopping.signal).read(() => ref.refresh())
      .then((result) => result ?? {}).catch(() => ({}));
    const recorded = agent && storedThread(agent);
    const mark = agent?.metadata?.[CHANNEL_KEY];
    const moved = Boolean((recorded && recorded !== link) || (mark && mark !== channel));
    if (agent && !moved && !isOrderUpManagedAgent(agent)) return { current: agent };
    // The import committed, so it holds a bridge slot until Paseo releases it.
    for (const reserve of reservations) reserve(change);
    if (!agent) throw new Error("Could not confirm the imported session. Retry to open it.");
    try {
      await ref.archive();
    } catch (error) {
      throw new Error(`session ${agentId} is not this thread's to open and could not be archived again: ${error?.message ?? error}`);
    }
    if (moved) throw movedSession();
    return { skipped: background(agent, revive) };
  };

  /** Read the members of `channel`, then their profiles in bounded batches. */
  const readMembers = async (channel) => {
    const listed = await cli("buzz", ["--format", "json", "channels", "members", "--channel", channel]);
    if (listed.code !== 0) throw failure("member read failed", listed);
    const rows = parse("member list", listed.stdout);
    if (!Array.isArray(rows)) throw new Error("invalid member list output");
    if (rows.length > MAX_MEMBERS) throw new Error(`channel has more than ${MAX_MEMBERS} members; mentions are unavailable`);
    const roles = new Map();
    for (const row of rows) {
      const pubkey = typeof row?.pubkey === "string" ? row.pubkey.toLowerCase() : "";
      if (HEX64.test(pubkey) && !roles.has(pubkey)) roles.set(pubkey, typeof row.role === "string" ? row.role : "member");
    }
    const keys = [...roles.keys()];
    const profiles = new Map();
    for (let start = 0; start < keys.length; start += PROFILE_BATCH) {
      const batch = keys.slice(start, start + PROFILE_BATCH);
      const got = await cli("buzz", ["--format", "json", "users", "get", ...batch.flatMap((key) => ["--pubkey", key])]);
      // A failed profile read leaves names unknown, so it fails like the bridge's mention preflight.
      if (got.code !== 0) throw failure("profile read failed", got);
      const list = parse("profile", got.stdout);
      if (!Array.isArray(list)) throw new Error("invalid profile output");
      for (const profile of list) {
        if (typeof profile?.pubkey === "string" && batch.includes(profile.pubkey)) profiles.set(profile.pubkey, profile);
      }
    }
    return { members: keys.map((pubkey) => ({ pubkey, name: profileName(profiles.get(pubkey)), role: roles.get(pubkey) })) };
  };

  // Worker navigation may reuse an owned bridge. Ordinary workspace joins
  // and background imports must keep their thread-mode composer semantics.
  const openDedicated = async (found, root) => {
    if (isOrderUpManagedAgent(found)) {
      throw new Error("This thread belongs to a background Order Up worker; follow its live card in the originating conversation.");
    }
    if (found.archivedAt) {
      const handle = found.persistence;
      if (handle?.provider !== found.provider || handle.sessionId !== root || !found.cwd) throw new Error("Worker unavailable");
      alive();
      const result = await cli("paseo", ["import", "--json", "--provider", found.provider,
        "--cwd", found.cwd, "--", root], IMPORT_TIMEOUT_MS);
      if (result.code !== 0 || parse("import", result.stdout)?.agentId !== found.id) throw new Error("Worker unavailable");
    }
    return { agentId: found.id, imported: Boolean(found.archivedAt) };
  };

  const start = ({ channel, root, directory, worker }, paseo, revive, admit) => {
    if (typeof channel !== "string" || !UUID.test(channel) || typeof root !== "string" || !HEX64.test(root)) {
      return Promise.reject(new Error("thread.open needs a channel UUID and a 64-character lowercase hex root id"));
    }
    const lower = channel.toLowerCase();
    const navigation = Boolean(worker && revive);
    return openOnce(`${lower}/${root}`, revive, navigation,
      () => openNow(lower, root, typeof directory === "string" ? directory : null, paseo, revive, admit, navigation));
  };

  return {
    /**
     * One open per thread at a time; a repeated request joins the running one.
     * `directory` names the workspace the request came from.
     * @param {{ channel: string, root: string, directory?: string, worker?: boolean }} input
     */
    open(input, paseo) {
      return start(input, paseo, true);
    },

    /**
     * Call `listener({channel, root, change, at})` whenever a thread gets a session
     * after route verification. The optional reserve callback counts physical
     * imports even when the subsequent verification fails.
     */
    onOpen(listener, reserve) {
      listeners.add(listener);
      if (reserve) reservations.add(reserve);
      return () => { listeners.delete(listener); reservations.delete(reserve); };
    },

    /** The stored records that name these handles or this thread. */
    records,

    /** The bound channels, owned and shared: `[{channel, directory, ...}]`. */
    bound: listWorkspaces,

    /** `open` without reviving an archived session: the thread watcher's import. */
    importNew(input, paseo, admit) {
      return start(input, paseo, false, admit);
    },

    /** The channel's members with the names `@Name` resolves against (`prepare_message`). */
    members({ channel, fresh }) {
      if (typeof channel !== "string" || !UUID.test(channel)) return Promise.reject(new Error("channel.members needs a channel UUID"));
      const lower = channel.toLowerCase();
      // A selection cannot join another tab’s pre-press roster, even during profile enrichment.
      if (fresh === true) return bounded(() => readMembers(lower));
      return shared(reading, lower, () => readMembers(lower));
    },

    /** Refuse new requests, drop waiting ones, and stop running helpers. */
    close() {
      stopping.abort();
      for (const { reject } of waiting.splice(0)) reject(new Error("the Buzz threads plugin is stopping"));
    },
  };
}
