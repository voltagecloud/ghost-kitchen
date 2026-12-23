import { readFile } from "node:fs/promises";
import path from "node:path";
import { withAgents, isBuzzProvider, pluginProviders } from "./providers.mjs";
import { ABOUTS_FILE, parseAbouts, reconcileNativeProfiles } from "./native-profiles.mjs";
import { applyWorkAccounts, assistantPolicy, loadWorkAccounts } from "./assistant-providers.mjs";

const MAX_BYTES = 256 * 1024;
async function boundedRead(file, read) {
  try {
    const text = await read(file, "utf8");
    if (Buffer.byteLength(text) > MAX_BYTES) throw new Error("managed config input exceeds size limit");
    return text;
  } catch (error) {
    if (error.code === "ENOENT") return null;
    throw error;
  }
}

/** Return only already-configured agent providers for this exact owner. */
export function configuredOwnedAgents(config, owner) {
  if (!owner) return [];
  return Object.entries(config.agents?.providers ?? {}).flatMap(([id, provider]) => {
    if (!isBuzzProvider(provider) || provider.command.includes("--threads")) return [];
    const option = (flag) => provider.command[provider.command.indexOf(flag) + 1];
    if (!provider.command.includes("--owner") || option("--owner") !== owner ||
        !provider.command.includes("--agent")) return [];
    return [{ id, label: provider.label, agent: option("--agent"),
      ...(provider.command.includes("--channel") ? { channel: option("--channel") } : {}) }];
  });
}

/**
 * The agent watcher's cached relay abouts. Reload never queries the relay; an
 * unreadable cache leaves every about unknown, so profile notes stay as they are.
 */
export async function readAbouts(env, read = readFile) {
  if (!env.PASEO_HOME) return new Map();
  try {
    const text = await boundedRead(path.join(env.PASEO_HOME, ABOUTS_FILE), read);
    return text === null ? new Map() : parseAbouts(text);
  } catch {
    console.warn("paseo-managed-config: agent abouts unavailable; keeping profile notes and retrying next reload");
    return new Map();
  }
}

/**
 * Rebuild the work account providers from the mounted accounts file. A
 * missing file removes them; an unreadable or invalid one keeps the current
 * ones and is logged without its contents. Never throws.
 */
export async function reconcileWorkAccounts(config, { env = process.env, read = readFile, credentialsFile } = {}) {
  // Production reads the file with its own byte bound; tests inject `read`.
  const loaded = await loadWorkAccounts(env, { credentialsFile, ...(read === readFile ? {} : { read }) });
  if (loaded.error !== undefined) {
    console.warn(`paseo-managed-config: kept the work account providers: ${loaded.error}`);
  }
  return applyWorkAccounts(config, loaded, assistantPolicy(env));
}

/** Reconcile inside Paseo's config mutation queue; never write from the watcher. */
export async function reconcileManagedConfig(config, { env = process.env, read = readFile } = {}) {
  const withAccounts = await reconcileWorkAccounts(config, { env, read });
  const owner = env.BUZZ_PASEO_OWNER ?? "";
  if (!owner) return withAccounts;
  const text = await boundedRead(env.BUZZ_PASEO_AGENTS_FILE ?? "/etc/paseo-buzz/agents/agents.json", read);
  const agents = text === null ? configuredOwnedAgents(withAccounts, owner) : JSON.parse(text);
  return reconcileNativeProfiles(withAgents(withAccounts, agents, owner, pluginProviders(env)), agents, owner, await readAbouts(env, read));
}

/** A stale native whole-list save cannot delete an enrolled managed profile. */
export function preserveOmittedManagedProfiles(current, patch, persisted) {
  if (!Array.isArray(patch?.agentProfiles)) return patch;
  const ledger = persisted.daemon?.buzzManagedAgentProfiles;
  const activeIds = new Set((ledger?.profiles ?? []).map((entry) => entry.id));
  // A whole-list save may predate an account or owner change. Keep only the
  // current daemon-generated assistant, never an editor-supplied binding.
  if (ledger?.assistants?.length) {
    const reserved = new Set(ledger.assistants.map((entry) => entry.id));
    const others = patch.agentProfiles.filter((entry) => !reserved.has(entry?.id));
    const active = ledger.assistants.find((entry) => entry.owner === ledger.owner);
    const assistant = active && current.agentProfiles?.find((entry) => entry.id === active.id);
    if (assistant) others.push(assistant);
    patch = { ...patch, agentProfiles: others };
  }
  const submittedIds = new Set(patch.agentProfiles.map((entry) => entry?.id));
  const omitted = (current.agentProfiles ?? []).filter((entry) => activeIds.has(entry.id) && !submittedIds.has(entry.id));
  return omitted.length ? { ...patch, agentProfiles: [...patch.agentProfiles, ...omitted] } : patch;
}

/** Persist native note ownership in the same write as the submitted profiles. */
export function preserveEditedNotes(previous, next, patch) {
  const ledger = previous?.buzzManagedAgentProfiles;
  if (!ledger || !Array.isArray(patch?.agentProfiles)) return next;
  const submitted = new Map(patch.agentProfiles.map((profile) => [profile.id, profile]));
  const prior = new Map((previous.agentProfiles ?? []).map((profile) => [profile.id, profile]));
  return { ...next, buzzManagedAgentProfiles: { ...ledger,
    profiles: ledger.profiles.map((entry) => submitted.has(entry.id) &&
      (entry.notesSeeded || prior.get(entry.id)?.notes || submitted.get(entry.id)?.notes)
      ? { ...entry, notesSeeded: true } : entry),
  } };
}
