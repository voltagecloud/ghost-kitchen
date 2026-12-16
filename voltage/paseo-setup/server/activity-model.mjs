// Headline noise/spine selection adapted from the removed desktop client's
// agentSessionTranscriptPresentation.ts and BotActivityBar.tsx (f2893b240c^).
import { REASONS, effectiveState } from './progress.mjs';

export const UNKNOWN = 'Activity unavailable — no authorized current telemetry or verified thread binding; delegation or pre-delegation history may limit visibility.';
export const LOST = 'Activity unknown — subscription lost or freshness unverified.';
/** How long one discovery's public-owner answers and summaries hold: the marker cache TTL. */
export const MARKER_TTL_MS = 60_000;
const clip = value => typeof value === 'string' ? value.trim().split('\n')[0].slice(0, 240) : '';
export function headline(event) {
  const update = event.payload?.params?.update;
  if (!update) return null;
  if (['tool_call', 'tool_call_update'].includes(update.sessionUpdate)) return clip(update.title) || null;
  if (update.sessionUpdate === 'plan') return 'Planning';
  if (update.sessionUpdate === 'agent_message_chunk') return clip(update.content?.text).slice(0, 72) || null;
  // Raw metadata, user echoes, and lifecycle setup noise do not displace work.
  return null;
}

/**
 * A summary-based row (Decision 2) at `nowSecs`: the state of a public
 * owner's summary while `effectiveState` finds it fresh, labeled `summary`
 * with its time; otherwise Unknown with its reason. A private owner's agent
 * never shows a live state.
 */
export function summaryRow(agent, nowSecs) {
  const { state, reason } = effectiveState(agent, nowSecs);
  if (state === 'private') return { state: 'unknown', reason: 'Unknown: owner keeps activity private.', source: '', at: null };
  if (state === 'unknown') return { state: 'unknown', reason: `Unknown: ${reason || REASONS.stale}`, source: '', at: null };
  return { state, reason: clip(agent.text), source: 'summary', at: agent.at };
}

/** Work item -> stations -> agents; transport state is never persisted. */
export function createModel({ channel, root, now = Date.now }) {
  const rows = new Map();
  let generation = now(), ready = false, connected = false;
  let pending = [], pendingBytes = 0, overflow = false;
  let notice = 'Discovering agent participants…';
  // The raw rows of the last successful discovery and when it ran: their
  // state is decided again at every snapshot, never only on read.
  let summaries = new Map(), paused = null, progressAt = -Infinity;
  const ensure = (pubkey, name = pubkey.slice(0, 12)) => {
    if (!rows.has(pubkey) && rows.size < 100) rows.set(pubkey, { pubkey, name: clip(name), state: 'unknown', reason: UNKNOWN });
    return rows.get(pubkey);
  };
  // Remember provenance immediately, even before EOSE. Readiness gates
  // presentation, not whether a signed thread binding was witnessed.
  const rememberBinding = message => {
    const event = message.event;
    if (event?.channelId !== channel || event.payload?.threadRootEventId !== root
      || typeof event.turnId !== 'string' || !Number.isSafeInteger(event.seq)
      || !/^[0-9a-f]{64}$/.test(message.agent ?? '')) return;
    const started = Date.parse(event.startedAt), at = Date.parse(event.timestamp);
    if (!Number.isFinite(started) || !Number.isFinite(at) || at > now() + 5000) return;
    const row = ensure(message.agent);
    if (!row || row.started > started || (row.started === started && row.turn && row.turn !== event.turnId)) return;
    if (row.turn !== event.turnId) {
      row.turn = event.turnId; row.started = started; row.seq = -1;
      row.done = false; row.decision = ''; row.message = ''; row.headline = '';
      row.state = 'unknown'; row.reason = LOST;
    }
  };
  return {
    /**
     * Summary-based states from `server/progress.mjs` rows (`agents`, with
     * `name`), and the thread's pause (`{ name }` of who paused it, or null).
     * They show only for rows without fresh live telemetry: live wins.
     * Each snapshot re-checks a summary's age, and after [`MARKER_TTL_MS`]
     * without a successful discovery every summary row shows Unknown and no
     * row shows the pause: the owner's public answer, the summary and the
     * pause are no longer current.
     */
    progress(agents, pause) {
      summaries = new Map(); progressAt = now();
      for (const agent of agents.slice(0, 100)) {
        const row = ensure(agent.pubkey, agent.name);
        if (!row) continue;
        summaries.set(agent.pubkey, agent);
      }
      paused = pause;
    },
    roster(agents) { notice = ''; for (const agent of agents.slice(0, 100)) { const row = ensure(agent.pubkey, agent.name); if (row) row.name = clip(agent.name) || row.name; } },
    discoveryFailed() { notice = 'Agent discovery unavailable — retrying; the last confirmed roster remains visible.'; },
    reconnect() { pending = []; pendingBytes = 0; overflow = false; generation = now(); ready = false; connected = false; for (const row of rows.values()) { row.state = 'unknown'; row.reason = LOST; } },
    lost() { connected = false; for (const row of rows.values()) { row.state = 'unknown'; row.reason = LOST; } },
    accept(message) {
      if (message.type === 'ready') {
        ready = true; connected = true;
        const replay = pending; pending = []; pendingBytes = 0;
        if (!overflow) for (const frame of replay) this.accept(frame);
        return;
      }
      if (message.type === 'frame' && !ready) {
        rememberBinding(message);
        if (overflow) return;
        pendingBytes += JSON.stringify(message).length;
        if (pending.length >= 1000 || pendingBytes > 2 * 1024 * 1024) { pending = []; overflow = true; return; }
        pending.push(message); return;
      }
      const event = message.event;
      if (message.type !== 'frame' || !event || event.channelId !== channel) return;
      const thread = event.payload?.threadRootEventId;
      let row = rows.get(message.agent);
      if (thread && thread !== root) return;
      if (thread !== root && (!row || row.turn !== event.turnId)) return;
      row ??= ensure(message.agent);
      if (!row || typeof event.turnId !== 'string' || !Number.isSafeInteger(event.seq)) return;
      const at = Date.parse(event.timestamp);
      // TurnCompletionGuard uses context_for, without startedAt. Only a
      // previously bound signer+turn may supply that missing timestamp.
      const started = event.startedAt ? Date.parse(event.startedAt)
        : row.turn === event.turnId ? row.started : NaN;
      if (!Number.isFinite(at) || !Number.isFinite(started) || at > now() + 5000) return;
      if (row.started > started || (row.started === started && row.turn && row.turn !== event.turnId)) return;
      if (row.turn === event.turnId && event.seq <= row.seq) return;
      if (row.turn !== event.turnId) {
        row.turn = event.turnId; row.started = started; row.seq = -1; row.done = false; row.decision = ''; row.headline = ''; row.message = '';
        row.state = 'unknown'; row.reason = UNKNOWN;
      }
      row.seq = event.seq;
      // History can bind a turn, but cannot assert a current state. EOSE alone
      // does not make an old queued event live: check its original timestamp.
      if (!ready || at < generation || now() - at > 30000 || row.done) return;
      row.seen = at;
      if (event.kind === 'turn_started' || event.kind === 'turn_liveness') {
        row.state = 'working'; row.reason = '';
      }
      const title = headline(event);
      if (title) row.headline = title;
      // Only an explicit human decision marker triggers andon. Ordinary text,
      // tool execution, and a normal completion never create an alarm.
      const text = event.payload?.params?.update?.sessionUpdate === 'agent_message_chunk'
        ? event.payload.params.update.content?.text : null;
      if (typeof text === 'string') {
        row.message = ((row.message ?? '') + text).slice(0, 512);
        const decision = /^Needs you:\s*(\S[^\n]*)/i.exec(row.message.trim());
        if (decision) row.decision = clip(decision[1]);
      }
      if (event.kind === 'turn_completed') {
        row.done = true; row.state = row.decision ? 'needs-you' : 'stopped'; row.reason = row.decision || 'Turn completed';
      }
    },
    snapshot() {
      return { notice, workItem: { id: root, channel, stations: [{ id: 'thread', agents: [...rows.values()].map(row => {
        const stale = !connected || (!row.done && (!row.seen || now() - row.seen > 30000));
        // Own agents keep their live lamp while it is fresh.
        if (!stale) return { pubkey: row.pubkey, name: row.name, state: row.state, reason: row.reason, headline: row.headline || '', root, source: 'live', at: null };
        // A pause, like a summary, holds only for the marker TTL after the
        // last successful discovery: the thread may have been resumed since.
        const expired = now() - progressAt >= MARKER_TTL_MS;
        const summary = summaries.get(row.pubkey);
        if (summary && expired) {
          return { pubkey: row.pubkey, name: row.name, state: 'unknown', reason: `Unknown: ${REASONS.stale}`, headline: '', root, source: '', at: null };
        }
        if (paused && !expired) return { pubkey: row.pubkey, name: row.name, state: 'paused', reason: `Paused by ${clip(paused.name)}`, headline: '', root, source: '', at: null };
        if (summary) return { pubkey: row.pubkey, name: row.name, ...summaryRow(summary, Math.floor(now() / 1000)), headline: '', root };
        return { pubkey: row.pubkey, name: row.name, state: 'unknown',
          reason: row.seen ? LOST : row.reason, headline: row.headline || '', root, source: '', at: null };
      }) }] } };
    },
  };
}

/** Match buzz_core::nip10: a reply marker is required; last valid markers win.
 * A generic event reference or a lone root marker is not thread membership. */
export function inThread(event, channel, selectedRoot) {
  if (event?.kind !== 9 || !Array.isArray(event.tags) || !event.tags.some(t => t[0] === 'h' && t[1] === channel)) return false;
  let root, reply;
  for (const tag of event.tags) {
    if (tag[0] !== 'e' || !/^[0-9a-fA-F]{64}$/.test(tag[1] ?? '')) continue;
    if (tag[3] === 'root') root = tag[1];
    if (tag[3] === 'reply') reply = tag[1];
  }
  return (reply ? root ?? reply : event.id) === selectedRoot;
}
