// Native Paseo launch profiles for the owner's assistant and configured workers.
// Ownership lives outside the profile: stock Paseo's editor replaces a profile
// with its known fields and deliberately drops profile extension metadata.
import { createHash, randomUUID } from "node:crypto";
import { ASSISTANT_PROVIDER, personalAssistantProviders } from "./channels/shared/threads.mjs";
import { buzzProviders, HEX_PUBKEY, MAX_AGENTS } from "./providers.mjs";

export const LEDGER_KEY = "buzzManagedAgentProfiles";
/** The agent watcher's cache of each owned agent's relay `about`, in PASEO_HOME. */
export const ABOUTS_FILE = "buzz-agent-abouts.json";
/** Longest note, in code points, derived from an agent's `about`. */
export const MAX_NOTE_CHARS = 500;
const MAX_ABOUTS_BYTES = 256 * 1024;
const record = (value) => value !== null && typeof value === "object" && !Array.isArray(value);
const own = (value, key) => Object.hasOwn(value, key);

function assistantId(owner) {
  return `buzz-assistant-${createHash("sha256").update(owner).digest("hex")}`;
}

function profileData(config) {
  const daemon = config?.daemon ?? {};
  if (!record(daemon)) throw new Error("native profile daemon config must be an object");
  const profiles = daemon.agentProfiles ?? [];
  if (!Array.isArray(profiles)) throw new Error("native profiles must be an array");
  const ids = new Set();
  for (const profile of profiles) {
    if (!record(profile) || !["id", "name", "provider"].every((key) => typeof profile[key] === "string")) {
      throw new Error("native profile must have string id, name and provider fields");
    }
    if (ids.has(profile.id)) throw new Error("native profile ids must be unique");
    ids.add(profile.id);
  }
  const ledger = daemon[LEDGER_KEY];
  if (ledger !== undefined) {
    if (!record(ledger) || ledger.version !== 1 || typeof ledger.owner !== "string" ||
        (ledger.owner !== "" && !HEX_PUBKEY.test(ledger.owner)) ||
        !Array.isArray(ledger.profiles) || ledger.profiles.length > MAX_AGENTS) {
      throw new Error("invalid native profile ownership ledger");
    }
    const managedIds = new Set(), agents = new Set();
    for (const entry of ledger.profiles) {
      if (!record(entry) || typeof entry.id !== "string" || !entry.id ||
          typeof entry.agent !== "string" || !HEX_PUBKEY.test(entry.agent) ||
          typeof entry.defaultName !== "string" || managedIds.has(entry.id) || agents.has(entry.agent) ||
          (own(entry, "enrollment") && typeof entry.enrollment !== "string") ||
          (own(entry, "notesSeeded") && typeof entry.notesSeeded !== "boolean")) {
        throw new Error("invalid native profile ownership entry");
      }
      managedIds.add(entry.id);
      agents.add(entry.agent);
    }
    if (ledger.profiles.length && !HEX_PUBKEY.test(ledger.owner)) throw new Error("invalid native profile ledger owner");
    const retired = ledger.retired ?? [];
    if (!Array.isArray(retired)) throw new Error("invalid retired native profiles");
    const retiredAgents = new Set();
    for (const entry of retired) {
      if (!record(entry) || typeof entry.id !== "string" || !entry.id ||
          typeof entry.owner !== "string" || !HEX_PUBKEY.test(entry.owner) ||
          typeof entry.agent !== "string" || !HEX_PUBKEY.test(entry.agent) ||
          managedIds.has(entry.id) || retiredAgents.has(`${entry.owner}:${entry.agent}`) ||
          (entry.owner === ledger.owner && agents.has(entry.agent))) {
        throw new Error("invalid retired native profile ownership entry");
      }
      managedIds.add(entry.id);
      retiredAgents.add(`${entry.owner}:${entry.agent}`);
    }
    const assistants = ledger.assistants === undefined ? [] : ledger.assistants;
    if (!Array.isArray(assistants)) throw new Error("invalid assistant profiles");
    const owners = new Set();
    for (const entry of assistants) {
      if (!record(entry) || typeof entry.owner !== "string" || !HEX_PUBKEY.test(entry.owner) ||
          typeof entry.id !== "string" || !new RegExp(`^${assistantId(entry.owner)}(?:-(?:[2-9]|[1-9][0-9]+))?$`).test(entry.id) ||
          owners.has(entry.owner) || managedIds.has(entry.id)) {
        throw new Error("invalid assistant profile ownership entry");
      }
      owners.add(entry.owner);
      managedIds.add(entry.id);
    }
  }
  return { profiles, ledger };
}

/** Copy only native profile data from a retained home into a fresh hosted config. */
export function preserveNativeProfiles(fresh, previous) {
  profileData(previous);
  const daemon = previous?.daemon ?? {};
  const preserved = {};
  for (const key of ["agentProfiles", LEDGER_KEY]) {
    if (own(daemon, key)) preserved[key] = structuredClone(daemon[key]);
  }
  return { ...fresh, daemon: { ...fresh.daemon, ...preserved } };
}

/**
 * An agent's relay `about` as a one-line profile note. The text is untrusted:
 * whitespace runs become one space, control, format (including bidi) and
 * unpaired surrogate characters are removed, and the length is capped.
 */
export function profileNote(about) {
  if (typeof about !== "string") return "";
  const text = about.replace(/\s+/g, " ").replace(/[\p{Cc}\p{Cf}\p{Cs}]/gu, "").replace(/ {2,}/g, " ").trim();
  const chars = [...text];
  return chars.length > MAX_NOTE_CHARS ? `${chars.slice(0, MAX_NOTE_CHARS - 1).join("").trimEnd()}…` : text;
}

/**
 * Parse the agent watcher's about cache into a Map from agent pubkey to about.
 * Throws on malformed input; callers then treat every about as unknown.
 * `reconcileNativeProfiles` sanitizes each about where it becomes a note.
 */
export function parseAbouts(text) {
  if (Buffer.byteLength(text) > MAX_ABOUTS_BYTES) throw new Error("agent about cache exceeds size limit");
  const cache = JSON.parse(text);
  if (!record(cache) || cache.version !== 1 || !record(cache.abouts)) throw new Error("invalid agent about cache");
  const result = new Map(Object.entries(cache.abouts).filter(([agent, about]) => HEX_PUBKEY.test(agent) && typeof about === "string"));
  Object.defineProperty(result, "enrollments", { value: record(cache.enrollments) ? cache.enrollments : {} });
  return result;
}

/** Seed an empty managed note once; preserve edits and intentional clears. */
function managedNotes(existing, entry, about) {
  const notes = existing?.notes;
  if (entry?.notesSeeded || notes) return { notes, notesSeeded: true };
  return about ? { notes: about, notesSeeded: true } : { notes };
}

/** Stable across provider renames; never derived from an editable display name. */
export function nativeProfileId(owner, agent) {
  return `buzz-agent-${createHash("sha256").update(`${owner}:${agent}`).digest("hex")}`;
}

// Keep an owner's ID reserved through account removal and stale editor saves.
// A provider change affects new launches only. Do not transfer model options,
// mode, permissions or creation prompts between harnesses.
function assistantProfile(config, owner, assistants, used) {
  if (!owner) return;
  if (!personalAssistantProviders(config.agents?.providers ?? {}).length) return;
  let entry = assistants.find((item) => item.owner === owner);
  if (!entry) {
    const base = assistantId(owner);
    let id = base;
    for (let n = 2; used.has(id); n++) id = `${base}-${n}`;
    entry = { owner, id };
    assistants.push(entry);
  }
  return { id: entry.id, name: "Personal Assistant", provider: ASSISTANT_PROVIDER };
}

/**
 * Reconcile a complete validated roster into native profiles without mutating
 * config. Only ledger-owned entries can be changed or removed. User profiles
 * survive byte-for-byte at the JSON value level, including name/id collisions.
 * Managed presentation/options edits survive; provider/model remain bound to
 * the configured agent. Deleting a managed profile recreates it while enrolled.
 * Removing an agent removes its managed profile, including any presentation
 * edits, but never removes a separately created user profile for that provider.
 * `abouts` maps agent pubkeys to their relay `about`; an unseeded empty note
 * takes its first nonempty about. Later changes never replace the stored note.
 * Retired ids remain owned: a stale native editor whole-list save cannot bring
 * them back as user profiles. Tombstones never expire or evict. Like stock
 * Paseo's profile list, retained user data has no extra count limit here:
 * accumulated history must not prevent startup or provider removal.
 */
export function reconcileNativeProfiles(config, agents, owner, abouts = new Map()) {
  // Keep the provider and native-profile acceptance boundaries identical.
  buzzProviders(agents, owner, ["claude", "codex", "copilot", "cursor", "opencode", "pi", "omp", "antigravity", "hoplite", "muse", "mistral-vibe"]);
  const candidates = new Map();
  for (const agent of agents) {
    if (!candidates.has(agent.agent)) candidates.set(agent.agent, []);
    candidates.get(agent.agent).push(agent);
  }
  const identities = new Set(candidates.keys());
  const { profiles, ledger } = profileData(config);
  const active = ledger?.profiles ?? [];
  const retired = [...(ledger?.retired ?? [])];
  for (const entry of active) {
    if (ledger.owner !== owner || !identities.has(entry.agent)) {
      retired.push({ id: entry.id, owner: ledger.owner, agent: entry.agent });
    }
  }
  const assistants = [...(ledger?.assistants ?? [])];
  const managedIds = new Set([...active, ...retired, ...assistants].map((entry) => entry.id));
  const previous = new Map((ledger?.owner === owner ? active : []).map((entry) => [entry.agent, entry]));
  const returning = new Map(retired.filter((entry) => entry.owner === owner).map((entry) => [entry.agent, entry]));
  const byId = new Map(profiles.map((profile) => [profile.id, profile]));
  const kept = profiles.filter((profile) => !managedIds.has(profile.id));
  // Retired ids are reserved too: only the same owner+agent may reactivate one.
  const used = new Set([...kept.map((profile) => profile.id), ...managedIds]);
  const nextProfiles = [], nextEntries = [];
  for (const pubkey of [...identities].sort()) {
    const old = previous.get(pubkey);
    const existing = old ? byId.get(old.id) : undefined;
    // Older rosters may bind one identity to several legacy channels. Keep
    // every provider, but expose one profile. Retain its current binding when
    // possible; otherwise select by provider id, independent of roster order.
    const choices = candidates.get(pubkey).toSorted((a, b) => a.id < b.id ? -1 : a.id > b.id ? 1 : 0);
    const agent = choices.find((entry) => entry.id === existing?.provider) ?? choices[0];
    const reactivated = returning.get(pubkey);
    let id = old?.id ?? reactivated?.id ?? nativeProfileId(owner, agent.agent);
    if (!old && !reactivated) {
      const base = id;
      let suffix = 2;
      while (used.has(id)) id = `${base}-${suffix++}`;
      used.add(id);
    }
    const name = existing && existing.name !== old.defaultName ? existing.name : agent.label;
    // Parsed disk caches must match the enrollment that initiated the lookup.
    const matching = !abouts.enrollments || (old?.enrollment && abouts.enrollments[pubkey] === old.enrollment);
    const about = matching && abouts.has(pubkey) ? profileNote(abouts.get(pubkey)) : undefined;
    const { notes, notesSeeded } = managedNotes(existing, old, about);
    const profile = { ...existing, id, name, provider: agent.id, model: "buzz" };
    if (notes === undefined) delete profile.notes;
    else profile.notes = notes;
    nextProfiles.push(profile);
    nextEntries.push({ id, agent: agent.agent, defaultName: agent.label, enrollment: old?.enrollment ?? randomUUID(), ...(notesSeeded === undefined ? {} : { notesSeeded }) });
  }
  const assistant = assistantProfile(config, owner, assistants, used);
  // Publish one creation target with a static model list. The daemon resolves
  // it before any adapter runs. Even a direct ACP probe cannot start a model.
  if (assistant || config.agents?.providers?.[ASSISTANT_PROVIDER]) {
    const providers = { ...config.agents.providers };
    delete providers[ASSISTANT_PROVIDER];
    if (assistant) {
      nextProfiles.push(assistant);
      providers[ASSISTANT_PROVIDER] = {
        extends: "acp", enabled: true, label: assistant.name,
        command: ["/usr/local/bin/node", "--version"],
        models: [{ id: "auto", label: "Automatic", isDefault: true }],
        paseoTools: { enabled: false },
      };
    }
    config = { ...config, agents: { ...config.agents, providers } };
  }
  const nextIds = new Set(nextEntries.map((entry) => entry.id));
  const nextRetired = retired.filter((entry) => !nextIds.has(entry.id));
  return {
    ...config,
    daemon: {
      ...config.daemon,
      agentProfiles: [...kept, ...nextProfiles],
      [LEDGER_KEY]: {
        version: 1, owner, profiles: nextEntries,
        ...(assistants.length ? { assistants } : {}),
        ...(nextRetired.length ? { retired: nextRetired } : {}),
      },
    },
  };
}
