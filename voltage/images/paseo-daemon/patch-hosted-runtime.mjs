// Hosted Paseo 0.22.4. Browsing conversations must not resume one interactive
// provider (and its MCP children) per composer just to populate slash commands.
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const root = process.argv[2] ?? "/opt/paseo/packages/server/dist/server/server";
function patch(file, before, after) {
  const path = join(root, file);
  const source = readFileSync(path, "utf8");
  if (source.split(before).length !== 2 || source.includes(after)) {
    throw new Error("Review hosted runtime policy before upgrading " + file);
  }
  writeFileSync(path, source.replace(before, after));
}

// A client can be replaced while its probe is running. Paseo's in-flight
// table otherwise coalesces across clients with the same draft config.
const managerFile = "agent/agent-manager.js";
patch(managerFile,
  `const existing = this.draftCommandsInFlight.get(requestKey);
        if (existing) {
            return existing;`,
  `const existing = this.draftCommandsInFlight.get(requestKey);
        if (existing?.client === client) {
            return existing.pending;`);
patch(managerFile, "this.draftCommandsInFlight.get(requestKey) === pending",
  "this.draftCommandsInFlight.get(requestKey)?.pending === pending");
patch(managerFile, "this.draftCommandsInFlight.set(requestKey, pending);",
  "this.draftCommandsInFlight.set(requestKey, { client, pending });");

// Keep only the last matching catalog per provider client. Changing providers,
// accounts, model or workspace cannot reuse a different draft's commands.
// AgentManager coalesces concurrent probes and closes the session in finally.
async function hostedCommands(catalogs, manager, stored) {
  const config = {
    provider: stored.provider,
    cwd: stored.cwd,
    model: stored.config.model,
    modeId: stored.lastModeId ?? stored.config.modeId ?? undefined,
    thinkingOptionId: stored.config.thinkingOptionId ?? undefined,
  };
  const client = manager.requireClient(config.provider);
  const key = manager.draftRequestKey(config);
  const cached = catalogs.get(client);
  if (cached?.key === key && cached.expires > Date.now()) return cached.commands;
  const entry = { key };
  catalogs.set(client, entry);
  const commands = await manager.listDraftCommands(config);
  // An older request can finish after a new one. Only its own entry changes.
  entry.commands = commands;
  entry.expires = Date.now() + 30_000;
  return commands;
}

patch("session.js", "export class Session {",
  `const hostedCatalogs = new WeakMap();
${hostedCommands}
export class Session {`);

// Use the same temporary session as a new composer. Never copy the stored
// session handle, tool grants or MCP environment into a draft.
patch("session.js", `            const agent = !stored?.archivedAt && (existing || stored)`,
  `            if (!existing && stored && !stored.archivedAt && !stored.internal && !stored.owner &&
                (stored.provider === "codex" || stored.provider === "claude") &&
                stored.config?.model?.trim() && stored.config.model.trim() !== "default") {
                const commands = await hostedCommands(hostedCatalogs, this.agentManager, stored);
                this.emit({
                    type: "list_commands_response",
                    payload: { agentId, commands: dedupeSlashCommands(commands), error: null, requestId },
                });
                return;
            }
            const agent = !stored?.archivedAt && (existing || stored)`);

// Change only the minimum wait. Keep Paseo's session handle, family, pending
// work, provider safety checks and final revalidation inside the close lane.
patch(managerFile, "parentAgentId: getParentAgentIdFromLabels(agent.labels) ?? undefined,",
  `parentAgentId: getParentAgentIdFromLabels(agent.labels) ?? undefined,
                hostedPersonal: !agent.owner && (agent.provider === "codex" || agent.provider === "claude"),`);
patch("agent/idle-runtime-cleanup/index.js",
  "if (timestamp - idleSince < IDLE_PERIOD_MS)",
  `const delay = family.every(member => member.hostedPersonal)
                    ? 5 * 60000 : IDLE_PERIOD_MS;
                if (timestamp - idleSince < delay)`);
