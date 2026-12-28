// Watch the owner's bound workspace channels for new thread roots and import
// each one as a thread session in its workspace, through the same
// `createThreads()` open that the app's Open thread uses. An import only
// loads the thread: it sends no prompt and mentions no one, so no agent starts.
//
// The relay is read with the gateway's buzz CLI; `threads.bound()` (the owner's
// `buzz paseo workspace list`: owned workspaces plus the `shared` channels
// when the CLI reports them) decides which channels are watched, so the
// watcher reads no channel that is not in that list.
import { dirname, join } from "node:path";
import { boundedRead, bridgeCapacity, managedAdmission, MAX_BRIDGES, reservationId, withImportLock } from "./bridge-capacity.mjs";
import { bridgeProvider, liveBinding, readBudget, reusedProviders } from "./handoffs.mjs";
import { storedThread } from "../shared/handoffs.mjs";
import { PROVIDER, holdsSession, importId, sessionIdOf } from "../shared/threads.mjs";
import { agentRecords } from "./agent-records.mjs";
import { liveAgents } from "./threads.mjs";
import { open, readFile, rename } from "node:fs/promises";
import { readChannel, run, summarize } from "./activity.mjs";

/** The first import of a channel reaches back this far, by thread activity. */
export const FIRST_SECS = 7 * 24 * 60 * 60;
/** Threads the first import of a channel takes, most recently active first. */
export const FIRST_LIMIT = 25;
/** The watcher imports nothing while the daemon has this many live Buzz bridges. */
export const MAX_LIVE = MAX_BRIDGES;
const AGENT_PAGE = 200;
/** New roots imported per channel and tick; more stay waiting. */
export const NEW_LIMIT = 25;
/** Each read starts this long before the last one, for late or skewed events. */
export const OVERLAP_SECS = 10 * 60;
export const INTERVAL_MS = 60_000;
/** Waits before the next attempt of a failed import; after the last, it is given up. */
export const RETRY_MS = [60_000, 5 * 60_000, 15 * 60_000, 60 * 60_000];
/** How long the state of a channel that no workspace binds is kept. */
export const RETIRED_SECS = 30 * 24 * 60 * 60;
const MAX_CHANNELS = 64;
const MAX_HANDLED = 4096;
const VERSION = 1;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const HEX64 = /^[0-9a-f]{64}$/;

const record = (value) => value !== null && typeof value === "object" && !Array.isArray(value);

/**
 * The valid part of a saved state; anything malformed is dropped. Per channel
 * `work` holds one entry per root awaiting import: `{at, retry?: {attempts, next}}`.
 * Older files kept these in `waiting`, `started` and `retry`; they read as work.
 */
export function parseState(text) {
  const parsed = JSON.parse(text);
  const channels = {};
  if (!record(parsed) || parsed.version !== VERSION || !record(parsed.channels)) return { channels };
  const roots = (value) => Object.entries(record(value) ? value : {}).filter(([root, at]) => HEX64.test(root) && Number.isSafeInteger(at));
  for (const [channel, entry] of Object.entries(parsed.channels)) {
    if (!UUID.test(channel) || !record(entry) || !Number.isSafeInteger(entry.cursor)) continue;
    const handled = Object.fromEntries(roots(entry.handled)), work = {};
    const retryOf = (item) => (record(item) && Number.isSafeInteger(item.attempts) && Number.isFinite(item.next)
      ? { attempts: item.attempts, next: item.next } : undefined);
    for (const [root, item] of Object.entries(record(entry.work) ? entry.work : {})) {
      if (HEX64.test(root) && record(item) && Number.isSafeInteger(item.at)) work[root] = { at: item.at, ...(retryOf(item.retry) && { retry: retryOf(item.retry) }) };
    }
    // An import that was in flight may not have created its session: retry it.
    for (const [root, at] of [...roots(entry.started), ...roots(entry.waiting)]) work[root] ??= { at };
    for (const [root, item] of Object.entries(record(entry.retry) ? entry.retry : {})) {
      if (HEX64.test(root) && retryOf(item)) (work[root] ??= { at: entry.cursor }).retry = retryOf(item);
    }
    for (const root of Object.keys(handled)) delete work[root];
    const p = entry.pending;
    const pending = record(p) && [p.from, p.until, p.top].every(Number.isSafeInteger) ? { from: p.from, until: p.until, top: p.top } : null;
    channels[channel.toLowerCase()] = {
      cursor: entry.cursor, handled, work, ...(pending && { pending }),
      ...(Number.isSafeInteger(entry.retiredAt) ? { retiredAt: entry.retiredAt } : {}),
    };
  }
  return { channels };
}

/**
 * The watcher. `attach(paseo)` gives it the plugin's Paseo API, which Paseo
 * 0.19 hands to handlers and hooks but not to the plugin's start; the first
 * attach starts the ticks. `tick()` runs one pass and is exported for tests.
 * State lives in `stateFile`: per channel, the read cursor, the roots already
 * handled (imported, found, archived, skipped over a bound or given up) and
 * the `work` still to import, each root once, with its retry deadline after a
 * failure. A handled root is never imported again, so a session the owner
 * deleted or archived does not come back. Every open of a thread, the app's
 * as well as the watcher's, records its root handled the moment its session
 * exists; a root whose import had not created one by a crash stays work.
 */
export function createThreadWatch({ owner, threads, stateFile, admission = managedAdmission, maxLive = MAX_LIVE, scanMs = 10_000, providers = reusedProviders(), exec = run, now = Date.now, intervalMs = INTERVAL_MS, log = () => {} }) {
  const stop = new AbortController();
  let nextWarning = 0;
  let budget = null;
  let nextRecordWarning = 0;
  // Set for the rest of a pass once reservations fill every free slot: only a
  // root that holds one of them can still import.
  let reserved = null;
  let paseo = null, state = null, timer = null, running = null, closed = false, loading = null, saving = Promise.resolve();
  // Set when the state could not be saved: imports stop until a save works,
  // so a crash cannot forget an import and revive a session later.
  let unsaved = false;

  const load = async () => {
    try { return parseState(await readFile(stateFile, "utf8")); }
    catch (error) {
      if (error?.code === "ENOENT") return { channels: {} };
      // Starting over would import the latest threads again, including ones
      // the owner deleted. Stop until the file is readable or removed.
      throw new Error(`state unreadable (${error?.message ?? error}); not importing until it is fixed or removed`);
    }
  };
  const ensure = async () => {
    if (state) return state;
    loading ??= load().then((loaded) => (state ??= loaded)).finally(() => { loading = null; });
    return loading;
  };
  const write = async () => {
    const text = `${JSON.stringify({ version: VERSION, channels: state.channels })}\n`;
    try {
      const file = await open(`${stateFile}.tmp`, "w", 0o600);
      try { await file.writeFile(text); await file.sync(); } finally { await file.close(); }
      await rename(`${stateFile}.tmp`, stateFile);
      unsaved = false;
      return true;
    } catch (error) {
      // The next save writes the whole state again; no import runs before it.
      log(`thread watch state not saved: ${error?.message ?? error}`);
      unsaved = true;
      return false;
    }
  };
  /** Saves run one at a time, each writing the state as it is then. */
  const save = () => (saving = saving.then(write, write));

  // Count a session immediately, but only retire work for a verified route.
  const reserve = () => {
    if (!budget) return;
    budget.live++;
  };
  const unlisten = threads.onOpen(async ({ channel, root, at }) => {
    const entry = (await ensure()).channels[channel];
    if (!entry || (root in entry.handled && !(root in entry.work))) return;
    entry.handled[root] = at;
    delete entry.work[root];
    await save();
  }, reserve);

  const listChannels = async () => [...new Set((await threads.bound()).map((ws) => ws.channel.toLowerCase()))];

  /** Share restore’s cap across thread and worker bridges. Native chats use neither. */
  const countSessions = (alias, target, previous) => boundedRead(async signal => {
    let candidate;
    const capacity = admission ? await bridgeCapacity(exec, signal) : null;
    // Snapshot a moved alias before the final listing so any sessions
    // created during a slow timeline read are included in the census.
    let verified;
    if (previous && !previous.archivedAt) {
      const live = await liveBinding(paseo, previous.id, readBudget(signal));
      if (live.current.provider === PROVIDER && live.recorded && live.recorded !== target) verified = live.current;
    }
    const sessions = new Set();
    const cursors = new Set();
    let cursor, live = 0;
    // Unarchived sessions only: the bound is bridge slots, never history.
    for (;;) {
      signal.throwIfAborted();
      const listed = await liveAgents(paseo, cursor);
      if (!Array.isArray(listed.entries) || listed.entries.length > AGENT_PAGE ||
          typeof listed.pageInfo?.hasMore !== "boolean" || (listed.pageInfo.hasMore && !listed.entries.length)) {
        throw new Error("incomplete Paseo agent page");
      }
      for (const { agent } of listed.entries) {
        const managedBackground = Boolean(agent.background || agent.labels?.["order-up.run"] || agent.labels?.["kitchen.run"]);
        if (admission) {
          const provider = agent.persistence?.provider ?? agent.provider;
          if (typeof provider !== "string" || !provider) throw new Error("missing Paseo agent provider");
          for (const id of [sessionIdOf(agent.persistence), agent.persistence?.sessionId, agent.persistence?.nativeHandle]) {
            if (id) {
              sessions.add(`${provider}\0${id}`);
              if (managedBackground) sessions.add(`${PROVIDER}\0${id}`);
            }
            if (!managedBackground && provider === PROVIDER && id === alias && HEX64.test(alias)) {
              if (candidate && candidate !== agent) throw new Error("ambiguous thread alias");
              candidate = agent;
            }
          }
        }
        if (admission || agent.archivedAt || managedBackground) continue;
        const provider = agent.persistence?.provider ?? agent.provider;
        // The plugin can register buzz-threads without an ACP config entry.
        if (!provider || provider === PROVIDER || provider.startsWith(`${PROVIDER}/`) || await bridgeProvider({ provider }, providers)) live++;
      }
      if (listed.pageInfo.hasMore === false) {
        if (!admission) return { live };
        // Keep the original handle in the claim census. Only waive its
        // collision when the verified session still owns the alias.
        const moved = !!verified && !!candidate && candidate.id === verified.id &&
          candidate.updatedAt === verified.updatedAt &&
          candidate.lastUserMessageAt === verified.lastUserMessageAt &&
          candidate.activeTurn?.turnId === verified.activeTurn?.turnId &&
          storedThread(candidate) === storedThread(verified);
        return { live: capacity.limit - capacity.free, free: capacity.free, contention: capacity.contention, sessions, moved };
      }
      cursor = listed.pageInfo.nextCursor;
      if (!cursor || cursors.has(cursor)) throw new Error("the Paseo agent list did not advance");
      cursors.add(cursor);
    }
  }, scanMs, stop.signal);

  /** An unanswered record lookup, as opposed to a failed import. */
  const lookupFailed = (error) => { throw Object.assign(error, { recordLookup: true }); };

  /**
   * Import one root: it is handled once its session exists, or its retry is
   * scheduled. Returns true when pending reservations kept it from being tried.
   */
  const importRoot = async (channel, entry, root, item) => {
    try {
      // Resolve workspaces, relay events and duplicate sessions before taking
      // the writer lock. Only the final recount and dispatch need exclusion.
      const admit = (dispatch, sessions, alias) => withImportLock(dirname(stateFile), async claims => {
        const current = await countSessions(sessions[1], `buzz://message?channel=${channel}&id=${root}`, alias).catch(error => {
          budget = null;
          log("thread watch paused: final agent recount failed; retrying next tick");
          throw error;
        });
        stop.signal.throwIfAborted();
        const collisions = current.moved ? [root] : sessions;
        if (entry.work[root] !== item || collisions.some(id => [id, importId(id)].some(value => current.sessions.has(`${PROVIDER}\0${value}`)))) {
          budget = null;
          throw new Error("thread changed during recount");
        }
        // An archived record of this root appeared: an import would revive it.
        const appeared = await boundedRead(() => threads.records([root], `buzz://message?channel=${channel}&id=${root}`), scanMs, stop.signal).catch(lookupFailed);
        if (appeared.some(agent => agent.archivedAt && holdsSession(agent.persistence, root) && agent.persistence.provider === PROVIDER)) {
          budget = null;
          throw new Error("thread changed during recount");
        }
        const exhausted = () => {
          if (now() >= nextWarning) {
            log("thread watch paused: check bridge slots and pending imports; retrying next tick");
            nextWarning = now() + 15 * 60_000;
          }
          return new Error("automatic import capacity exhausted");
        };
        const full = () => claims.others(`${PROVIDER}\0${root}`) >= current.free;
        claims.reconcile(current.sessions);
        // A committed import may since have been archived; its record shows it.
        if (full() && current.free) {
          const stored = await boundedRead(signal => agentRecords(join(dirname(stateFile), "agents"), undefined, signal), scanMs, stop.signal).catch(lookupFailed);
          claims.reconcile(stored.sessions);
        }
        if (!current.free || current.live >= maxLive) {
          budget = null;
          throw exhausted();
        }
        // Slots are free but reserved: the roots holding them must still run.
        if (full()) {
          reserved = claims.pending();
          throw Object.assign(exhausted(), { reserved: true });
        }
        return claims.dispatch(PROVIDER, root, dispatch, { json: true });
      });
      const result = await threads.importNew({ channel, root }, paseo, admission ? admit : undefined);
      entry.handled[root] = item.at;
      delete entry.work[root];
      if (result.imported) log(`imported thread ${root.slice(0, 8)} of ${channel}`);
      // Record each import at once, so a crash cannot import it twice.
      if (result.imported) await save();
    } catch (error) {
      if (closed || entry.work[root] !== item || !budget || error?.errcode === 5) return;
      if (error?.reserved) return true;
      // A failed record lookup says nothing about this import: it spends no
      // attempt. One record naming only this thread delays only this thread;
      // otherwise no root can be checked, so the tick pauses.
      if (error?.recordLookup) {
        if (error.thisThread) item.retry = { attempts: item.retry?.attempts ?? 0, next: now() + RETRY_MS[0] };
        else budget = null;
        if (error.thisThread || now() >= nextRecordWarning) {
          log(`thread watch could not check thread ${root.slice(0, 8)} of ${channel}: ${error.message}`);
          if (!error.thisThread) nextRecordWarning = now() + 15 * 60_000;
        }
        return;
      }
      // A concurrent reopen may have won the last slot. Even if it has
      // already exited, the denial must not spend this root's failure budget.
      if (admission) {
        const after = await bridgeCapacity(exec, stop.signal).catch(() => null);
        if (closed || entry.work[root] !== item) return;
        if (!after || !after.free || after.contention !== budget.contention) {
          budget = null;
          if (now() >= nextWarning) {
            log("thread watch paused: bridge capacity changed or unavailable; retrying next tick");
            nextWarning = now() + 15 * 60_000;
          }
          return;
        }
      }
      const attempts = (item.retry?.attempts ?? 0) + 1;
      if (attempts > RETRY_MS.length) {
        log(`gave up importing thread ${root.slice(0, 8)} of ${channel}: ${error?.message ?? error}`);
        entry.handled[root] = item.at;
        delete entry.work[root];
      } else {
        log(`thread ${root.slice(0, 8)} of ${channel} not imported (${error?.message ?? error}); retrying`);
        item.retry = { attempts, next: now() + RETRY_MS[attempts - 1] };
      }
    }
  };

  const watchChannel = async (channel) => {
    const nowSecs = Math.floor(now() / 1000);
    const floor = nowSecs - FIRST_SECS;
    const first = !state.channels[channel];
    const since = first ? floor : Math.max(state.channels[channel].cursor - OVERLAP_SECS, floor);
    // A failed read throws before the channel has state, so its first import runs again.
    const { events, truncated, completeFrom } = await readChannel(exec, channel, since, since);
    const entry = state.channels[channel] ??= { cursor: 0, handled: {}, work: {} };
    delete entry.retiredAt;
    const known = (root) => root in entry.handled || root in entry.work;
    /** Queue every unknown openable root of `read`; record the others handled. */
    const take = (read) => {
      const roots = summarize(read, () => "").threads.filter((thread) => thread.startedAt !== null && !known(thread.root));
      for (const thread of roots) {
        if (thread.openable) entry.work[thread.root] = { at: thread.startedAt };
        else entry.handled[thread.root] = thread.startedAt;
      }
    };
    if (first) {
      // The first read takes the latest FIRST_LIMIT threads active within the
      // window; the rest are recorded handled. Older ones are not imported.
      const read = summarize(events, () => "").threads;
      const wanted = read.filter((thread) => thread.openable && thread.lastAt >= floor)
        .sort((a, b) => b.lastAt - a.lastAt || a.root.localeCompare(b.root)).slice(0, FIRST_LIMIT);
      for (const thread of wanted) entry.work[thread.root] = { at: thread.lastAt };
      for (const thread of read) if (thread.startedAt !== null && !known(thread.root)) entry.handled[thread.root] = thread.startedAt;
      if (truncated || completeFrom > since) log(`thread watch read of ${channel} hit its bound; older new threads in it are not imported`);
    } else {
      take(events);
      // A read keeps the newest messages only. The unread range before it is
      // kept as a continuation, read from its newer end on the next passes.
      if (truncated || completeFrom > since) {
        // `top` is the newest unread second seen so far: the same newest-200 window
        // seen again adds nothing, while a higher one reopens the range up to it.
        const top = completeFrom - 1, old = entry.pending;
        entry.pending = !old ? { from: since, until: top, top }
          : { from: Math.min(since, old.from), until: top > old.top ? top : old.until, top: Math.max(top, old.top) };
        log(`thread watch read of ${channel} hit its bound; the rest is read next pass`);
      } else if (entry.pending && entry.pending.until < entry.pending.from) delete entry.pending;
    }
    // The selection is recorded before any import, so a restart resumes it
    // instead of choosing again and taking the rest of the first read as old.
    if (!(await save())) return;
    if (entry.pending && !first) {
      const from = Math.max(entry.pending.from, floor);
      // A finished range stays as an empty one, so the same newest window is not read as new.
      if (entry.pending.until >= from) {
        const more = await readChannel(exec, channel, from, from, channel, entry.pending.until);
        take(more.events);
        if (more.truncated || more.completeFrom > from) entry.pending = { from, until: more.completeFrom - 1, top: entry.pending.top };
        else entry.pending = { from, until: from - 1, top: entry.pending.top };
        if (!(await save())) return;
      }
    }
    // Newest first, at most NEW_LIMIT attempts per pass; the rest stay work. A
    // failed root waits for its deadline, whatever else is queued.
    let attempts = 0;
    for (const [root, item] of Object.entries(entry.work)) {
      if (item.at < floor) delete entry.work[root];
    }
    const queue = Object.entries(entry.work).sort(([ra, a], [rb, b]) => b.at - a.at || ra.localeCompare(rb));
    for (const [root, item] of queue) {
      if (closed) return;
      if (item.retry && item.retry.next > now()) continue;
      if (unsaved || attempts >= NEW_LIMIT || !budget) break;
      if (budget.live >= maxLive) {
        if (now() >= nextWarning) {
          log(`thread watch paused: reached Buzz bridge budget (${budget.live}/${maxLive}); queued threads retry automatically`);
          nextWarning = now() + 15 * 60_000;
        }
        break;
      }
      if (reserved && !reserved.has(reservationId(`${PROVIDER}\0${root}`))) continue;
      // A root blocked by reservations does not use up the pass's limit.
      if (!(await importRoot(channel, entry, root, item))) attempts++;
    }
    // The next read starts at `cursor - OVERLAP_SECS`: an older root cannot be new again.
    entry.cursor = Math.max(entry.cursor, nowSecs);
    const keep = Math.min(entry.cursor - OVERLAP_SECS, entry.pending?.from ?? Infinity);
    const kept = Object.entries(entry.handled).filter(([, at]) => at >= keep).sort(([, a], [, b]) => b - a).slice(0, MAX_HANDLED);
    entry.handled = Object.fromEntries(kept);
  };

  const pass = async () => {
    await ensure();
    // A save that failed last pass is retried first; imports resume once it works.
    if (unsaved && !(await save())) return;
    let channels;
    try { channels = await listChannels(); }
    catch (error) { log(`thread watch skipped: ${error?.message ?? error}`); return; }
    const nowSecs = Math.floor(now() / 1000);
    // A channel no workspace binds any more is not read; its state waits in case it is bound again.
    for (const [channel, entry] of Object.entries(state.channels)) {
      if (channels.includes(channel)) continue;
      entry.retiredAt ??= nowSecs;
      if (nowSecs - entry.retiredAt > RETIRED_SECS) delete state.channels[channel];
    }
    const retired = Object.entries(state.channels).filter(([, entry]) => entry.retiredAt !== undefined)
      .sort(([, a], [, b]) => a.retiredAt - b.retiredAt);
    while (Object.keys(state.channels).length > MAX_CHANNELS && retired.length) delete state.channels[retired.shift()[0]];
    reserved = null;
    try { budget = await countSessions(); }
    catch {
      if (now() >= nextWarning) {
        log("thread watch paused: cannot count sessions; check bridge capacity, provider config and agent list pagination; retrying next tick");
        nextWarning = now() + 15 * 60_000;
      }
      budget = null;
    }
    for (const channel of channels) {
      if (closed || unsaved) return;
      try { await watchChannel(channel); }
      catch (error) { log(`thread watch read of ${channel} failed: ${error?.message ?? error}`); }
      await save();
    }
    await save();
  };

  /** One pass at a time; a tick during a pass joins it. */
  const tick = () => {
    if (closed || !paseo) return Promise.resolve();
    running ??= pass().catch((error) => {
      if (error?.errcode !== 5) log(`thread watch failed: ${error?.message ?? error}`);
    }).finally(() => {
      running = null;
      clearTimeout(timer);
      if (!closed) { timer = setTimeout(tick, intervalMs); timer.unref?.(); }
    });
    return running;
  };

  return {
    tick,
    /** Take the plugin's Paseo API; the first one starts the watcher. */
    attach(api) {
      if (closed || paseo || !api) return;
      paseo = api;
      void tick();
    },
    async close() {
      closed = true;
      stop.abort();
      unlisten?.();
      clearTimeout(timer);
      await running;
    },
  };
}
