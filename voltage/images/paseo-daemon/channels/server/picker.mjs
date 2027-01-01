// The stock desktop and mobile draft forms both consume the provider snapshot.
// This synthetic catalog is a presentation boundary only. Never register it as
// an adapter or persist a chat with this provider.
import { createHash } from "node:crypto";
import path from "node:path";
import { ASSISTANT_PROVIDER } from "../shared/threads.mjs";
import { run } from "./activity.mjs";
import { directoryPattern, verifiedWorkers, workerArgs } from "./workspace-roster.mjs";

// Stock preferences are per provider. With a constant ID the form replaces a
// removed preferred model with the default before Send reaches the daemon.
// Scope preferences to the available identities, independent of display order.
const catalogId = agents => "buzz.chat." + digest(agents.map(row => row.id).sort()).slice(0, 32);
export const isPicker = id => /^buzz\.chat\.[a-f0-9]{32}$/.test(id);
const personal = "Personal Assistant";
const shared = /^@([a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12})$/;
const digest = value => createHash("sha256").update(JSON.stringify(value)).digest("hex");

function choices(owner, channel, workers) {
  // Prefer a channel-specific binding. Alias order in the mount is immaterial.
  const seen = new Set();
  const rows = [];
  for (const worker of workers.sort((a, b) => Number(!!b.bound) - Number(!!a.bound) || a.provider.localeCompare(b.provider))) {
    if (seen.has(worker.pubkey)) continue;
    seen.add(worker.pubkey);
    const clean = worker.label.normalize("NFKC").replace(/[\p{Cc}\p{Cf}\p{Cs}]/gu, "")
      .replace(/\s+/g, " ").trim();
    const label = Array.from(clean).slice(0, 72).join("") || "Agent";
    // A cached choice must never follow a reused provider ID to a different recipient.
    const id = digest([owner, channel, worker.pubkey, worker.provider]);
    rows.push({ id, label, provider: worker.provider });
  }
  const names = [personal.toLowerCase(), ...rows.map(row => row.label.toLowerCase())];
  const reserved = new Set(names);
  for (const row of rows.sort((a, b) => a.id.localeCompare(b.id))) {
    const name = row.label;
    if (names.indexOf(name.toLowerCase()) === names.lastIndexOf(name.toLowerCase())) continue;
    let length = 8;
    do {
      row.label = "(" + row.id.slice(0, length) + ") " + name;
      length += 4;
    } while (reserved.has(row.label.toLowerCase()));
    reserved.add(row.label.toLowerCase());
  }
  return rows.sort((a, b) => a.label.localeCompare(b.label));
}

export function createPicker({ env = process.env, exec = run, read } = {}) {
  async function authorized(cwd) {
    const owner = env.BUZZ_PASEO_OWNER;
    if (!cwd || !env.HOME || path.dirname(cwd) !== path.join(env.HOME, "workspaces")) return [];
    const directory = path.basename(cwd);
    const channel = shared.exec(directory)?.[1];
    if (!/^[a-f0-9]{64}$/.test(owner) || (!channel && !directoryPattern.test(directory))) {
      throw new Error("Unknown workspace");
    }
    const result = await exec("buzz", workerArgs(owner, directory), 5000);
    if (result.code !== 0) throw new Error("Workspace access unavailable");
    const verified = await verifiedWorkers(result.stdout, directory, owner, read);
    if (channel && channel !== verified.channel) throw new Error("Shared channel mismatch");
    return choices(owner, verified.channel, verified.workers);
  }

  return {
    async snapshot(cwd) {
      const agents = await authorized(cwd).catch(() => []);
      const provider = catalogId(agents);
      const entry = {
        provider, label: "Chat", enabled: true, status: "ready", source: "custom",
        // Paseo falls back to displaying and announcing the model ID when
        // description is absent. Only the recipient label belongs in the row.
        models: [
          { provider, id: "auto", label: personal, description: "", isDefault: true },
          ...agents.map(({ id, label }) => ({ provider, id, label, description: "" })),
        ],
        modes: [],
      };
      return { records: [{ entry, contentHash: digest(entry) }] };
    },

    // Saved preferences can name providers missing from the displayed catalog.
    // Reject the stale choice before allocating a chat or preparing attachments.
    requireChoice(config) {
      if (!isPicker(config.provider) || !config.model) {
        throw new Error("Choose Personal Assistant or a current workspace agent before sending.");
      }
    },

    async resolve(input, manager) {
      if (input.kind !== "session" || !isPicker(input.config.provider)) return input;
      const { cwd, model, ...config } = input.config;
      // Capture the live clients before the first asynchronous roster read.
      // A mutable provider ID alone cannot bind the launch to this choice.
      const clients = model === "auto" ? null : new Map(manager.clients);
      const agents = await authorized(cwd).catch(() => {
        throw new Error("Could not verify workspace access. Refresh the workspace and try again.");
      });
      const worker = agents.find(row => row.id === model);
      if (config.provider !== catalogId(agents) || (!worker && model !== "auto")) {
        throw new Error("This agent is no longer available here. Choose another agent.");
      }
      const expected = worker && clients.get(worker.provider);
      if (worker && (!expected || expected !== manager.clients.get(worker.provider))) throw changedRecipient();
      // Pass the guard only in transient launch options, never in stored config.
      const verifyRecipient = worker && ((provider, client) => {
        if (provider !== worker.provider || client !== expected || manager.clients.get(provider) !== expected) {
          throw changedRecipient();
        }
      });
      return { ...input, verifyRecipient, env: undefined, config: {
        ...config, cwd, provider: worker?.provider ?? ASSISTANT_PROVIDER,
        model: worker ? "buzz" : undefined, modeId: undefined, providerOptions: undefined,
        featureValues: undefined, env: undefined,
      } };
    },
  };
}

function changedRecipient() {
  return new Error("This agent changed during launch. Choose the recipient again.");
}

export const picker = createPicker();
